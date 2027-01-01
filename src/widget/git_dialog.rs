use ratatui::{
    buffer::Buffer,
    crossterm::event::{Event, KeyCode, KeyEvent},
    layout::Rect,
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::Widget,
};
use std::cell::RefCell;

use tui_input::{backend::crossterm::EventHandler, Input};

use crate::path_tree::FileTree;
use crate::widget::tree_query::{type_query, typing_keys, QueryKind, Toward, TreeQuery};
use crate::{
    background::{Cancel, Job, Loads},
    browse::{LinkAction, PageLink},
    color::ColorTheme,
    context::AppContext,
    event::{AppEvent, Sender},
    git::{
        fits_a_command_line, short_hash_len, stash_args, todo_action, AfterTask, BranchStatus,
        CommitHash, Conflict, ConflictWork, FastForward, FileChange, GitArgs, GitCommand, GitTask,
        Head, LineCount, LocalChangeFile, MergeConfig, NamedRef, Operation, PullType, PushCommits,
        PushTo, RemoteBranch, RemoteInfo, StagedRisks, Stash, FORCE, MAX_CONFLICT_STEPS,
        SHOWN_COMMITS,
    },
    keybind::UserEvent,
    keys::{register_moving_keys, KeyList, Keys},
    layout::{PanelLayout, RowMap, Target},
    search::{SearchKind, SearchOptions},
    widget::{
        file_tree::{
            count_spans, render_tree, CheckedFiles, FileTreeState, Folders, Root, TreeCursor,
            TreeView,
        },
        style::{
            change_span, check_mark, choice_arrows, focused_title, no_choice_arrows, panel_title,
            render_border_buttons, render_close_button, render_panel, render_panel_scrollbar,
            render_popup, tabs_shown,
        },
    },
};
use unicode_width::UnicodeWidthStr;

// What a fetch or push popup is set to from the sidebar: the remote to fetch, the branch to push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteFrom {
    Remote(String),
    Branch(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteAction {
    Fetch,
    Pull,
    Push,
}

// A branch or commit to check out, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutTarget {
    // a local branch
    Branch(String),
    // a new local branch `local` tracking the remote branch `remote_branch`, like "origin/main"
    Track {
        local: String,
        remote_branch: String,
    },
    // the local branch `local`, then fast-forwarded to its upstream `remote_branch`, which is ahead
    FastForward {
        local: String,
        remote_branch: String,
    },
    // a commit or a tag on no branch, shown as `label`: the tag, or the short hash
    Detach {
        revision: String,
        label: String,
    },
}

impl CheckoutTarget {
    pub fn label(&self) -> String {
        match self {
            CheckoutTarget::Branch(name) => name.clone(),
            CheckoutTarget::Track {
                local,
                remote_branch,
            } => format!("{local} (new, tracking {remote_branch})"),
            CheckoutTarget::FastForward {
                local,
                remote_branch,
            } => format!("{local} (fast-forward to {remote_branch})"),
            CheckoutTarget::Detach { label, .. } => format!("{label} (detached HEAD)"),
        }
    }

    fn args(&self) -> Vec<String> {
        match self {
            CheckoutTarget::Branch(name) | CheckoutTarget::FastForward { local: name, .. } => {
                vec![name.clone()]
            }
            // in full, a tag or a local branch can have the name of the remote branch; the local
            // branch named, as the popup does
            CheckoutTarget::Track {
                local,
                remote_branch,
            } => vec![
                "-b".into(),
                local.clone(),
                "--track".into(),
                format!("refs/remotes/{remote_branch}"),
            ],
            CheckoutTarget::Detach { revision, .. } => vec!["--detach".into(), revision.clone()],
        }
    }

    // Whether it checks out the branch or remote branch `name`.
    pub fn is_of(&self, name: &str) -> bool {
        match self {
            CheckoutTarget::Branch(branch) => branch == name,
            CheckoutTarget::Track { remote_branch, .. }
            | CheckoutTarget::FastForward { remote_branch, .. } => remote_branch == name,
            CheckoutTarget::Detach { .. } => false,
        }
    }
}

// Where a new branch starts or a tag goes: a commit, or a branch, remote branch or tag (a branch
// made from a remote branch tracks it). Never typed, so always one that exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartPoint {
    Commit(CommitHash),
    Ref(NamedRef),
}

impl StartPoint {
    // As the popup shows it: the short hash, or the name.
    fn label(&self) -> String {
        match self {
            StartPoint::Commit(hash) => hash.as_short_hash().to_string(),
            StartPoint::Ref(named) => named.name().to_string(),
        }
    }

    // As git takes it, in full so a branch and a tag of the same name can't be mixed up.
    fn revision(&self) -> String {
        match self {
            StartPoint::Commit(hash) => hash.as_str().to_string(),
            StartPoint::Ref(named) => named.full_name(),
        }
    }
}

// A file the stash popup lists, and whether it starts checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashFile {
    pub path: String,
    // its change letter, like the panel's
    pub symbol: &'static str,
    pub checked: bool,
    // staged as deleted, or as renamed from another name: git takes no such path to stash (with
    // --include-untracked, it fails after saving the stash), so only stashing all changes takes it
    pub staged_removal: bool,
}

// A commit listed in a popup: its full hash, and the line describing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogCommit {
    pub hash: CommitHash,
    pub line: String,
}

// The branches to delete whose commits are lost with them, see `Repository::unmerged_branches`.
#[derive(Debug, Default)]
pub struct Unmerged {
    // deleting them here only
    pub locally: Vec<String>,
    // deleting their upstreams too
    pub with_upstreams: Vec<String>,
}

#[derive(Debug)]
enum DialogKind {
    // `pruned` are the remotes pruned by the config, see `RemoteInfo::pruned`
    Fetch {
        pruned: Vec<String>,
        remote: Pick,
        prune: Check,
    },
    Pull {
        info: Box<RemoteInfo>,
        fields: PullFields,
        auto_stash_follows: AutoStashFollows,
    },
    Push {
        info: Box<RemoteInfo>,
        fields: PushFields,
    },
    // `task` over the commits on the remote branch `label` the branch never had, once checked
    PushOver {
        task: Box<GitTask>,
        label: String,
        remove: Check,
    },
    Rebase {
        onto: String,
        description: String,
        auto_stash: Check,
        // moving the branches in between, only with some, and whether the config does
        between: Option<(Check, bool)>,
    },
    Merge {
        source: String,
        description: String,
        merge_type: Choose<MergeType>,
        config: MergeConfig,
        can_fast_forward: bool,
    },
    Checkout {
        targets: Vec<CheckoutTarget>,
        target: Pick,
        local_changes: Choose<LocalChanges>,
    },
    CherryPick {
        commits: Vec<DialogCommit>,
        commit: Check,
        append_origin: Check,
    },
    Squash {
        commits: Vec<DialogCommit>,
        base: Option<String>,
        messages: Choose<SquashMessages>,
        auto_stash: Check,
    },
    Revert {
        commits: Vec<DialogCommit>,
        commit: Check,
    },
    // `head` is HEAD's commit as loaded, which it must still be, see `GitTask::verify`; None
    // on an unborn branch
    Reset {
        commit: DialogCommit,
        branch: String,
        head: Option<CommitHash>,
        mode: Choose<ResetMode>,
    },
    // files as `changes` changed them in `commit`
    ResetFile {
        commit: DialogCommit,
        changes: Vec<FileChange>,
        state: Choose<FileState>,
    },
    // `base` is where the rebase starts, None from the root
    Edit {
        commit: DialogCommit,
        base: Option<String>,
        auto_stash: Check,
    },
    Drop {
        commits: Vec<DialogCommit>,
        base: Option<String>,
        auto_stash: Check,
        behind_head: usize,
    },
    // where it may start, chosen with `from`
    CreateBranch {
        starts: Vec<StartPoint>,
        // the name on its remote of the first one, when it is a remote branch
        on_remote: Option<String>,
        tracks: Tracks,
        name: Text,
        from: Pick,
        checkout: Check,
    },
    // local branches, with those whose commits are on no other branch, and their upstreams
    // still on their remotes, which may be deleted too when there are some
    DeleteBranches {
        // each with its commit as loaded, which it must still be, see `GitTask::verify`
        branches: Vec<(String, CommitHash)>,
        unmerged: Unmerged,
        upstreams: Vec<RemoteBranch>,
        also_upstreams: Option<Check>,
    },
    // branches on their remotes, as (remote, branch)
    DeleteRemoteBranches {
        branches: Vec<RemoteBranch>,
    },
    // `upstream` is like "origin/main"
    // `upstreams` are the choices of the upstream field after None, the current one among them
    EditBranch {
        name: String,
        upstream: Option<String>,
        upstreams: Vec<String>,
        new_name: Text,
        new_upstream: Pick,
    },
    EditRemote {
        name: String,
        url: String,
        fields: RemoteFields,
    },
    AddRemote(RemoteFields),
    RemoveRemote {
        name: String,
    },
    CreateTag {
        at: StartPoint,
        name: Text,
        message: Text,
    },
    // `remote` is where they may be deleted too, when checked
    DeleteTags {
        names: Vec<String>,
        remote: Option<(String, Check)>,
    },
    // a stash like "stash@{0}"
    ApplyStash {
        name: String,
        target: CommitHash,
        index: Check,
        index_by_config: bool,
        pop: Check,
    },
    DropStashes {
        stashes: Vec<Stash>,
    },
    // links to open in the browser, or to copy: the pages of each remote
    // the remote and the page are chosen when there are several
    OpenLink {
        links: Vec<Vec<PageLink>>,
        action: LinkAction,
        remote: Option<Pick>,
        page: Option<Pick>,
    },
    // the parent or child to go to, one of several
    GoTo {
        commits: Vec<DialogCommit>,
        to: Pick,
    },
    // the files whose changes `task` discards, with the lines changed; none for lines of a diff
    Discard {
        task: Box<GitTask>,
        files: Vec<(LocalChangeFile, Option<LineCount>)>,
    },
    // a command made beforehand, like aborting a rebase, and what it loses
    Prepared {
        task: Box<GitTask>,
        warning: &'static str,
    },
    Commit {
        preview: Box<CommitPreview>,
        task: Box<GitTask>,
        no_verify: Check,
        // None until `GitDialog::look_up` starts reading them
        risks: Option<LookedUp<StagedRisks>>,
    },
    // the changes of the checked files on the local changes page
    Stash {
        message: Text,
        files: Files,
        // by their index in the tree, see `RowKind::File`
        stashed: Vec<StashFile>,
        hides_untracked: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct PullFields {
    remote: Pick,
    branch: Pick,
    how: Choose<PullType>,
    auto_stash: Check,
}

#[derive(Debug, Clone, Copy)]
struct PushFields {
    local_branch: Pick,
    remote: Pick,
    remote_branch: Text,
    tags: Check,
    force: Check,
    no_verify: Check,
}

// The name and URL of a remote.
#[derive(Debug, Clone, Copy)]
struct RemoteFields {
    name: Text,
    url: Text,
}

// The name and URL typed for a remote, see `RemoteFields`.
struct RemoteValues {
    name: String,
    url: String,
}

impl RemoteFields {
    fn new(form: &mut Form, name: &str, url: &str) -> Self {
        RemoteFields {
            name: form.text("Name", name, vec![], Need::Required),
            url: form.text("URL", url, vec![], Need::Required),
        }
    }
}

// Whether stashing on pull follows the config of how it pulls, see `RemoteInfo::auto_stash`, or was
// chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoStashFollows {
    Config,
    Chosen,
}

// The branches a rebase goes past, see `Repository::branches_between`.
#[derive(Debug, Default)]
pub struct Between {
    pub branches: Vec<String>,
    // whether the config moves them along (`rebase.updateRefs`)
    pub by_config: bool,
}

// The commit to make, shown in the popup confirming it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPreview {
    pub kind: CommitKind,
    pub subject: String,
    pub body: Vec<String>,
    // the staged files, compared to `base`, HEAD when None
    pub files: Vec<LocalChangeFile>,
    pub base: Option<String>,
}

// What committing does. `branch` is None on a detached HEAD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitKind {
    // a new commit, finishing the operation stopped when there is one
    New {
        branch: Option<String>,
        finishing: Option<Operation>,
    },
    AmendLast {
        branch: Option<String>,
    },
    // amending the commit a rebase stopped at to edit, then going on with the rebase
    AmendEditStop {
        commit: CommitHash,
    },
}

impl CommitKind {
    pub fn amends(&self) -> bool {
        !matches!(self, CommitKind::New { .. })
    }

    // Whether nothing keeps the commit once another is checked out; a rebase puts it on its branch.
    fn is_on_no_branch(&self) -> bool {
        matches!(
            self,
            CommitKind::New {
                branch: None,
                finishing: None,
            } | CommitKind::AmendLast { branch: None }
        )
    }

    // What it does and to what, like ("Commit to", "main").
    pub fn sentence(&self) -> (String, String) {
        let branch =
            |branch: &Option<String>| branch.clone().unwrap_or_else(|| "detached HEAD".into());
        match self {
            CommitKind::New {
                branch: on,
                finishing: Some(operation),
            } => (format!("Commit the {} on", operation.name()), branch(on)),
            CommitKind::New {
                branch: on,
                finishing: None,
            } => ("Commit to".into(), branch(on)),
            CommitKind::AmendLast { branch: on } => ("Amend the last commit on".into(), branch(on)),
            CommitKind::AmendEditStop { commit } => (
                "Amend".into(),
                format!("{}, then go on with the rebase", commit.as_short_hash()),
            ),
        }
    }
}

// The lines of the message, and the files, shown in the popup confirming a commit.
const COMMIT_PREVIEW_LINES: usize = 6;

// The fields of a popup are made with it, the handles below kept by its kind: a command can only
// read the fields of its own popup, see `Form`.

// A checkbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Check(usize);

// A text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Text(usize);

// The handle of a files field, see `Form::files`.
#[derive(Debug, Clone, Copy)]
struct Files(usize);

// One of a list of names, like the remotes, or a value that can't change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pick(usize);

// One of the options of `C`.
#[derive(Debug, PartialEq, Eq)]
struct Choose<C>(usize, std::marker::PhantomData<C>);

impl<C> Clone for Choose<C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C> Copy for Choose<C> {}

// The options of a choice field, in the order shown.
trait Choice: Copy + PartialEq + 'static {
    const ALL: &'static [Self];
    fn label(self) -> &'static str;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeType {
    FastForward,
    MergeCommit,
    FastForwardOnly,
    Squash,
    NoCommit,
}

impl Choice for MergeType {
    const ALL: &'static [Self] = &[
        MergeType::FastForward,
        MergeType::MergeCommit,
        MergeType::FastForwardOnly,
        MergeType::Squash,
        MergeType::NoCommit,
    ];

    fn label(self) -> &'static str {
        match self {
            MergeType::FastForward => "Fast-forward if possible",
            MergeType::MergeCommit => "Always create a merge commit",
            MergeType::FastForwardOnly => "Fast-forward only",
            MergeType::Squash => "Squash (commit in local changes)",
            MergeType::NoCommit => "Don't commit (edit in local changes)",
        }
    }
}

impl Choice for PullType {
    const ALL: &'static [Self] = &[
        PullType::FastForward,
        PullType::MergeCommit,
        PullType::FastForwardOnly,
        PullType::Rebase,
        PullType::RebaseMerges,
    ];

    fn label(self) -> &'static str {
        match self {
            PullType::FastForward => "Merge, fast-forward if possible",
            PullType::MergeCommit => "Merge, always with a merge commit",
            PullType::FastForwardOnly => "Fast-forward only",
            PullType::Rebase => "Rebase",
            PullType::RebaseMerges => "Rebase, keeping merge commits",
        }
    }
}

// Explicit, so what is chosen wins over the config.
fn pull_args(how: PullType) -> &'static [&'static str] {
    match how {
        PullType::FastForward => &["--no-rebase", "--ff"],
        PullType::MergeCommit => &["--no-rebase", "--no-ff"],
        PullType::FastForwardOnly => &["--no-rebase", "--ff-only"],
        PullType::Rebase => &["--rebase"],
        PullType::RebaseMerges => &["--rebase=merges"],
    }
}

impl MergeType {
    // What the config picks.
    fn of(config: MergeConfig) -> Self {
        match config.fast_forward {
            _ if config.squash => MergeType::Squash,
            _ if config.no_commit => MergeType::NoCommit,
            FastForward::Allowed => MergeType::FastForward,
            FastForward::Never => MergeType::MergeCommit,
            FastForward::Only => MergeType::FastForwardOnly,
        }
    }

    // What takes back the options of `config` it goes without.
    fn args_over(self, config: MergeConfig) -> impl Iterator<Item = &'static str> {
        let squash = config.squash && self != MergeType::Squash;
        let commit = config.no_commit && !self.leaves_changes();
        let squash = squash.then_some("--no-squash");
        squash.into_iter().chain(commit.then_some("--commit"))
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            MergeType::FastForward => &["--ff", "--no-edit"],
            MergeType::MergeCommit => &["--no-ff", "--no-edit"],
            MergeType::FastForwardOnly => &["--ff-only"],
            // --ff as merge.ff=false can't squash
            MergeType::Squash => &["--ff", "--squash"],
            MergeType::NoCommit => &["--no-ff", "--no-commit"],
        }
    }

    // Whether it leaves the changes to commit on the local changes page.
    fn leaves_changes(self) -> bool {
        matches!(self, MergeType::Squash | MergeType::NoCommit)
    }
}

// What a checkout does with the local changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalChanges {
    Keep,
    Stash,
    Discard,
}

impl Choice for LocalChanges {
    const ALL: &'static [Self] = &[
        LocalChanges::Keep,
        LocalChanges::Stash,
        LocalChanges::Discard,
    ];

    fn label(self) -> &'static str {
        match self {
            LocalChanges::Keep => "Keep",
            LocalChanges::Stash => "Stash and reapply",
            LocalChanges::Discard => "Discard",
        }
    }
}

// The message of a commit squashed into its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SquashMessages {
    Combine,
    Fixup,
}

impl Choice for SquashMessages {
    const ALL: &'static [Self] = &[SquashMessages::Combine, SquashMessages::Fixup];

    fn label(self) -> &'static str {
        match self {
            SquashMessages::Combine => "Combine the messages",
            SquashMessages::Fixup => "Keep the parent's message (fixup)",
        }
    }
}

// How a file is reset from a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileState {
    AtCommit,
    BeforeCommit,
}

impl Choice for FileState {
    const ALL: &'static [Self] = &[FileState::AtCommit, FileState::BeforeCommit];

    fn label(self) -> &'static str {
        match self {
            FileState::AtCommit => "At the commit",
            FileState::BeforeCommit => "Before the commit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResetMode {
    Mixed,
    Soft,
    Hard,
}

impl Choice for ResetMode {
    const ALL: &'static [Self] = &[ResetMode::Mixed, ResetMode::Soft, ResetMode::Hard];

    fn label(self) -> &'static str {
        match self {
            ResetMode::Mixed => "Mixed: keep the changes, unstaged",
            ResetMode::Soft => "Soft: keep the changes, staged",
            ResetMode::Hard => "Hard: discard the changes",
        }
    }
}

impl ResetMode {
    fn flag(self) -> &'static str {
        match self {
            ResetMode::Mixed => "--mixed",
            ResetMode::Soft => "--soft",
            ResetMode::Hard => "--hard",
        }
    }
}

// Whether a text field must be filled before the command runs, see `GitDialog::missing_field`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Required,
    Optional,
}

// Which remote branch a new branch starting from it tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tracks {
    // only one of the same name
    SameName,
    // what git picks by `branch.autoSetupMerge`, which is set
    ByConfig,
}

// The fields of a popup as it is made, giving the handles its kind keeps.
#[derive(Debug, Default)]
struct Form(Vec<(String, Field)>);

impl Form {
    fn push(&mut self, label: &str, field: Field) -> usize {
        self.0.push((label.into(), field));
        self.0.len() - 1
    }

    fn check(&mut self, label: &str, checked: bool) -> Check {
        Check(self.push(label, Field::Check(checked)))
    }

    // A text field, `options` completing it.
    fn text(&mut self, label: &str, value: &str, options: Vec<String>, need: Need) -> Text {
        Text(self.push(label, Field::text(value, options, need)))
    }

    // `value` chosen among `options`, else the first.
    fn pick(&mut self, label: &str, options: Vec<String>, value: &str) -> Pick {
        let index = options.iter().position(|o| o == value).or(Some(0));
        Pick(self.push(label, Field::Choice { options, index }))
    }

    fn files(&mut self, label: &str, field: FilesField) -> Files {
        Files(self.push(label, Field::Files(Box::new(field))))
    }

    fn fixed(&mut self, label: &str, value: String) -> Pick {
        Pick(self.push(label, Field::Fixed(value)))
    }

    fn choose<C: Choice>(&mut self, label: &str, value: C) -> Choose<C> {
        let options = C::ALL.iter().map(|c| c.label().to_string()).collect();
        let index = C::ALL.iter().position(|c| *c == value);
        let field = Field::Choice { options, index };
        Choose(self.push(label, field), std::marker::PhantomData)
    }
}

#[derive(Debug)]
enum Field {
    // one of the options, changed with left/right; None until one is chosen, which it must be
    Choice {
        options: Vec<String>,
        index: Option<usize>,
    },
    // any text, or one of the options with left/right
    Text {
        input: Input,
        options: Vec<String>,
        need: Need,
    },
    Check(bool),
    // a value that can't change, like the commit a branch starts from
    Fixed(String),
    // files with a checkbox each, in a file tree like every other, its keys while selected
    Files(Box<FilesField>),
}

#[derive(Debug)]
struct FilesField {
    tree: FileTreeState,
    checked: CheckedFiles,
    // the change letter of each file, by its index
    symbols: Vec<&'static str>,
    // the search and the filter typed, as in every file tree; the tree keeps the filter applied
    query: TreeQuery,
}

impl FilesField {
    // Shows the files `filter` keeps, with the search options of now.
    fn filter(&mut self, filter: Option<&str>, options: SearchOptions) {
        self.tree.set_filter(filter, options);
        let tree = &self.tree;
        self.checked.show(|path| tree.keeps(path));
    }
}

// The rows a files field shows at most, scrolling past them.
const FILES_HEIGHT: usize = 10;

// What a click in the popup is on, see `GitDialog::click`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogHit {
    Field(usize),
    // a chevron of a field with options
    Arrow(usize, Toward),
    // the rows of a files field
    Files(usize),
    // the text of a text field
    Text(usize),
    Cancel,
    Confirm,
}

#[derive(Debug)]
pub enum DialogOutcome {
    None,
    Close,
    Quit,
    // what the popup leads to, for the app once it closes: its git command, or the link chosen
    Send(Box<AppEvent>),
    Error(String),
}

// The conflicts a command runs into, looked for once its popup opens, see `GitDialog::conflicting`.
#[derive(Default)]
enum Conflicts {
    #[default]
    None,
    Unchecked(ConflictWork),
    Checking(Job<Option<Conflict>>),
    // the warning
    Found(String),
}

impl std::fmt::Debug for Conflicts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Conflicts::None => write!(f, "None"),
            Conflicts::Unchecked(_) => write!(f, "Unchecked"),
            Conflicts::Checking(_) => write!(f, "Checking"),
            Conflicts::Found(warning) => write!(f, "Found({warning:?})"),
        }
    }
}

// The commits of the push its fields make, read on another thread.
#[derive(Debug)]
struct PushLookup {
    to: PushTo,
    // None when git couldn't
    commits: LookedUp<Option<PushCommits>>,
}

// What a popup reads on another thread to show.
#[derive(Debug)]
enum LookedUp<T> {
    Reading(Job<T>),
    Read(T),
}

impl<T: Send + 'static> LookedUp<T> {
    // Before drawing: what was read, once it is.
    fn poll(&mut self) {
        if let LookedUp::Reading(job) = self {
            if let Some(read) = job.try_take() {
                *self = LookedUp::Read(read);
            }
        }
    }
}

// The git command a popup's fields make, see `GitDialog::command`.
type Command = Option<Result<GitTask, String>>;

// The popup confirming a git command, with its options: fetch, pull and push, and the commands
// on the commit graph like merge or checkout.
#[derive(Debug)]
pub struct GitDialog {
    title: &'static str,
    // the word for the command in the key hints, like "push"
    verb: &'static str,
    // what the command does, above the options
    intro: Vec<String>,
    kind: DialogKind,
    // the event that opened the popup, which runs the command too, so a double press runs it
    trigger: Option<UserEvent>,
    fields: Vec<(String, Field)>,
    selected: usize,
    // typing into the selected text field
    editing: bool,
    // the conflicts git would stop at, shown in the warning color once found
    conflicts: Conflicts,
    // the remote branch already having the commits it rewrites, see `GitDialog::pushed`
    pushed: Option<String>,
    // the commits a push brings, see `GitDialog::look_up`
    push: Option<PushLookup>,
    // the command as the fields make it, kept from one frame to the next: it can stash 100k paths;
    // made again once a field changes, see `change`
    task: RefCell<Option<Box<Command>>>,
    // what was checked out as it opened, see `GitTask::head`
    head: Option<Head>,
}

// Confirming waits for the conflicts to be checked, see `can_run`: the app keeps it meanwhile, and
// drops it once they are found, for the warning to show first, see `App::prepare_render`.
impl Loads for GitDialog {
    fn acts_on_loading(&self, event: UserEvent) -> bool {
        event == UserEvent::Confirm && self.is_checking_conflicts()
    }

    // Confirming does nothing until they are checked, see `handle_key`.
    fn load_for(&mut self, _: UserEvent) {}
}

impl GitDialog {
    fn with(
        title: &'static str,
        verb: &'static str,
        intro: Vec<String>,
        kind: DialogKind,
        form: Form,
    ) -> Self {
        let mut dialog = GitDialog {
            title,
            verb,
            intro,
            kind,
            fields: form.0,
            selected: 0,
            editing: false,
            trigger: None,
            conflicts: Conflicts::None,
            pushed: None,
            push: None,
            task: RefCell::default(),
            head: None,
        };
        // a text field first is typed in right away
        dialog.editing = dialog.can_edit();
        dialog
    }

    // About `head`, checked out as it opens, see `GitTask::head`.
    pub fn on_head(mut self, head: &Head) -> Self {
        self.head = Some(head.clone());
        self
    }

    // Warns that rewriting the commits, already on `remote_branch`, means force pushing them.
    pub fn pushed(mut self, remote_branch: Option<String>) -> Self {
        self.pushed = remote_branch
            .map(|b| format!("Already on {b}, pushing the rewrite needs a force push."));
        self
    }

    // Discards changes on the local changes page, with `task` made from what is selected.
    // `intro` says what is discarded, over the `files` with the lines changed in each.
    pub fn discard(
        intro: Vec<String>,
        files: Vec<(LocalChangeFile, Option<LineCount>)>,
        task: GitTask,
    ) -> Self {
        let task = Box::new(task);
        let kind = DialogKind::Discard { task, files };
        Self::with(" Discard changes ", "discard", intro, kind, Form::default())
    }

    // Aborts the rebase, merge, cherry-pick or revert in progress.
    pub fn abort(operation: Operation) -> Self {
        let task = GitTask {
            commands: vec![GitCommand::Resume(operation).args(["--abort"])],
            running: format!("Aborting the {}", operation.name()),
            done: format!("Aborted the {}", operation.name()),
            ..Default::default()
        };
        let intro = vec![format!(
            "Abort the {} and go back to where it started",
            operation.name()
        )];
        let kind = DialogKind::Prepared {
            task: Box::new(task),
            warning: "What was done since it started is lost.",
        };
        Self::with(" Abort ", "abort", intro, kind, Form::default())
    }

    // Skips the commit the rebase, cherry-pick or revert in progress stopped at, going on with the
    // next one.
    pub fn skip(operation: Operation) -> Self {
        let task = GitTask {
            commands: vec![GitCommand::Resume(operation).args(["--skip"])],
            running: format!("Skipping a commit of the {}", operation.name()),
            done: format!("Skipped a commit of the {}", operation.name()),
            ..Default::default()
        };
        let intro = vec![format!(
            "Skip the commit the {} stopped at and go on with the next one",
            operation.name()
        )];
        let kind = DialogKind::Prepared {
            task: Box::new(task),
            warning: "What the commit changes is dropped, its resolved conflicts too.",
        };
        Self::with(" Skip ", "skip", intro, kind, Form::default())
    }

    // Commits as `preview` shows; the commit key confirms it too.
    pub fn commit(preview: CommitPreview, task: GitTask) -> Self {
        let (title, verb) = if preview.kind.amends() {
            (" Amend ", "amend")
        } else {
            (" Commit ", "commit")
        };
        let mut form = Form::default();
        let no_verify = form.check("Skip the commit hooks (--no-verify)", false);
        let kind = DialogKind::Commit {
            preview: Box::new(preview),
            task: Box::new(task),
            no_verify,
            risks: None,
        };
        let mut dialog = Self::with(title, verb, vec![], kind, form);
        dialog.trigger = Some(UserEvent::Commit);
        dialog
    }

    // Stashes the changes of the files checked, shown as a list.
    // Those git doesn't track go too, unless the config `hides_untracked`.
    pub fn stash(stashed: Vec<StashFile>, hides_untracked: bool) -> Self {
        let intro = vec!["Stash the changes of the checked files".to_string()];
        let mut form = Form::default();
        let message = form.text("Message", "", vec![], Need::Optional);
        let paths = stashed.iter().map(|file| file.path.as_ref());
        let tree = FileTreeState::new(
            FileTree::new(paths),
            Folders::Open,
            Root::Hidden,
            TreeView::List,
        );
        let checked = CheckedFiles::new(stashed.iter().map(|f| (f.path.clone(), f.checked)));
        let symbols = stashed.iter().map(|file| file.symbol).collect();
        let field = FilesField {
            tree,
            checked,
            symbols,
            query: TreeQuery::default(),
        };
        let files = form.files("Files", field);
        let kind = DialogKind::Stash {
            message,
            files,
            stashed,
            hides_untracked,
        };
        Self::with(" Stash ", "stash", intro, kind, form)
    }

    fn stash_command(
        &self,
        message: Text,
        files: Files,
        stashed: &[StashFile],
        hides_untracked: bool,
    ) -> Result<GitTask, String> {
        let Field::Files(field) = &self.fields[files.0].1 else {
            unreachable!("the handle of a files field")
        };
        let checked: Vec<&StashFile> = stashed
            .iter()
            .enumerate()
            .filter(|&(index, _)| field.checked.contains(index))
            .map(|(_, file)| file)
            .collect();
        // all of them stash all changes, with no paths
        let all = checked.len() == stashed.len();
        if let Some(file) = checked.iter().find(|file| !all && file.staged_removal) {
            return Err(format!(
                "{} is staged as deleted or renamed, which git can't stash alone: \
                 check all files, or uncheck it",
                file.path
            ));
        }
        let (paths, target) = match checked.len() {
            0 => return Err("No files checked".into()),
            _ if all => (vec![], "all changes".to_string()),
            1 => (vec![checked[0].path.clone()], "1 file".to_string()),
            n => {
                let paths = checked.iter().map(|file| file.path.clone()).collect();
                (paths, format!("{n} files"))
            }
        };
        let names: Vec<&str> = paths.iter().map(String::as_str).collect();
        if !fits_a_command_line(&names) {
            return Err(format!(
                "{} files are more than git can stash by name: check all of them, or fewer",
                paths.len()
            ));
        }
        Ok(GitTask {
            commands: vec![stash_args(&paths, &self.text(message), hides_untracked)],
            running: format!("Stashing {target}"),
            done: format!("Stashed {target}"),
            ..Default::default()
        })
    }

    // The filter of the selected files.
    fn files_filter(&self) -> Option<&str> {
        match self.fields.get(self.selected) {
            Some((_, Field::Files(files))) => files.tree.filter(),
            _ => None,
        }
    }

    // The selected field when it is a files field.
    fn selected_files(&mut self) -> Option<&mut FilesField> {
        match self.fields.get_mut(self.selected) {
            Some((_, Field::Files(files))) => Some(files),
            _ => None,
        }
    }

    fn is_files_selected(&self) -> bool {
        matches!(self.fields.get(self.selected), Some((_, Field::Files(_))))
    }

    // Scrolls the files with the wheel, whatever is selected, as the other lists do.
    pub fn wheel(&mut self, field: usize, rows: isize) {
        if let Some((_, Field::Files(files))) = self.fields.get_mut(field) {
            files.tree.navigate(UserEvent::Wheel(rows));
        }
    }

    // The keys of the files while they are selected, as in every file tree; up from their first
    // row and down from their last go on to the fields around them. Whether it took `event`.
    fn files_event(&mut self, event: UserEvent) -> bool {
        use UserEvent::*;
        let Some(files) = self.selected_files() else {
            return false;
        };
        let (cursor, total) = (files.tree.cursor(), files.tree.rows().len());
        match event {
            NavigateUp | SelectUp if cursor == 0 => return false,
            NavigateDown | SelectDown if cursor + 1 >= total => return false,
            NavigateRight => files.tree.expand(),
            NavigateLeft => files.tree.collapse(),
            ToggleTreeView => files.tree.toggle_view(),
            Select => {
                if let Some(row) = files.tree.selected().cloned() {
                    files.checked.toggle(&row);
                }
                self.task.take();
            }
            _ => return files.tree.navigate(event),
        }
        true
    }

    // Starts on the first row of the files moved down into, or the last moved up into.
    fn enter_files(&mut self, toward: Toward) {
        if let Some(files) = self.selected_files() {
            files.tree.select_index(match toward {
                Toward::Next => 0,
                Toward::Previous => usize::MAX,
            });
        }
    }

    #[cfg(test)]
    pub fn intro(&self) -> &[String] {
        &self.intro
    }

    #[cfg(test)]
    pub fn commit_preview(&self) -> Option<&CommitPreview> {
        match &self.kind {
            DialogKind::Commit { preview, .. } => Some(preview),
            _ => None,
        }
    }

    // Typing into a text field, which takes every key.
    pub fn is_editing(&self) -> bool {
        self.editing || self.is_typing_filter()
    }

    // Typing the filter of the files, which takes every key, see `type_filter`.
    fn is_typing_filter(&self) -> bool {
        matches!(self.fields.get(self.selected), Some((_, Field::Files(files))) if files.query.is_editing())
    }

    // Types `key` into the filter of the files while it is typed, as in every file tree, see
    // `type_query`; whether it took it.
    pub fn type_filter(&mut self, ctx: &AppContext, key: KeyEvent) -> bool {
        let Some(files) = self.selected_files().filter(|f| f.query.is_editing()) else {
            return false;
        };
        if type_query(ctx, &mut files.query, key, SearchKind::Names) == Some(QueryKind::Filter) {
            let filter = files.query.typed_filter().map(String::from);
            files.filter(filter.as_deref(), ctx.search_options.get());
        }
        true
    }

    // Whether its key pressed twice quickly runs it unseen: not a push to a branch of another name,
    // like the main a branch was made from, which has to be confirmed with Enter.
    pub fn runs_unseen(&self) -> bool {
        match &self.kind {
            DialogKind::Push { fields, .. } => {
                self.pick_value(fields.local_branch) == self.text(fields.remote_branch)
            }
            _ => true,
        }
    }

    // Leaves confirming it to Enter alone.
    pub fn without_trigger(mut self) -> Self {
        self.trigger = None;
        self
    }

    // The event its key confirms it with besides Enter, like the key that opened it.
    pub fn trigger(&self) -> Option<UserEvent> {
        self.trigger
    }

    // Warns of the conflicts the command runs into, found by `work` once the popup opens, see
    // `check_conflicts`.
    pub fn conflicting(mut self, work: ConflictWork) -> Self {
        self.conflicts = Conflicts::Unchecked(work);
        self
    }

    // Starts looking for the conflicts on another thread, said in the popup meanwhile; `tx` wakes
    // the app up to show them, see `poll_conflicts`.
    pub fn check_conflicts(&mut self, tx: Sender) {
        self.conflicts = match std::mem::take(&mut self.conflicts) {
            // stopped once the popup closes, see `Job::read`
            Conflicts::Unchecked(work) => Conflicts::Checking(Job::read(tx, work)),
            conflicts => conflicts,
        };
    }

    // Shows the conflicts once found; returns whether some were found now.
    pub fn poll_conflicts(&mut self) -> bool {
        let Conflicts::Checking(job) = &self.conflicts else {
            return false;
        };
        let Some(conflict) = job.try_take() else {
            return false;
        };
        self.conflicts = match conflict {
            Some(conflict) => Conflicts::Found(self.conflict_warning(conflict)),
            None => Conflicts::None,
        };
        matches!(self.conflicts, Conflicts::Found(_))
    }

    // The warning of `conflict`, with the commit it stops at for the commands applying several
    // commits, all but merging.
    fn conflict_warning(&self, conflict: Conflict) -> String {
        let (commit, files) = match conflict {
            Conflict::At(commit, files) => (commit, files),
            Conflict::Unchecked(n) => {
                return format!(
                    "No conflicts in the first {MAX_CONFLICT_STEPS} commits, {n} more not checked."
                )
            }
        };
        let names = capped(files, 3).join(", ");
        let at = if matches!(self.kind, DialogKind::Merge { .. }) {
            String::new()
        } else {
            format!(" at {}", shorten_hash(&commit))
        };
        format!("Conflicts{at} in {names}.")
    }

    pub fn is_checking_conflicts(&self) -> bool {
        matches!(self.conflicts, Conflicts::Checking(_))
    }

    pub fn remote(action: RemoteAction, info: RemoteInfo) -> Result<Self, String> {
        let current = info.current_branch.clone();
        let default_remote = info
            .default_remote(current.as_deref())
            .cloned()
            .unwrap_or_default();
        let mut form = Form::default();
        let (title, verb, trigger, kind) = match action {
            RemoteAction::Fetch => {
                let remote = form.pick("Remote", info.remotes, &default_remote);
                let prune = info.pruned.contains(&default_remote);
                let prune = form.check("Remove branches gone from the remote (--prune)", prune);
                let kind = DialogKind::Fetch {
                    pruned: info.pruned,
                    remote,
                    prune,
                };
                (" Fetch ", "fetch", UserEvent::Fetch, kind)
            }
            RemoteAction::Pull => {
                // git would merge into the detached HEAD, a commit no branch keeps
                if current.is_none() {
                    return Err("Check out a branch to pull into it".into());
                }
                // only the remotes with a branch to pull, as fetched
                let remotes: Vec<String> = info
                    .remotes
                    .iter()
                    .filter(|r| info.remote_branches.get(*r).is_some_and(|b| !b.is_empty()))
                    .cloned()
                    .collect();
                if remotes.is_empty() {
                    return Err("No remote has a branch to pull, fetch first".into());
                }
                let remote = form.pick("Remote", remotes, &default_remote);
                let branch = form.pick("Branch", vec![], "");
                let how = form.choose("How", info.pull_type);
                let auto_stash = info.auto_stash(info.pull_type);
                let auto_stash = form.check("Stash and reapply local changes", auto_stash);
                let kind = DialogKind::Pull {
                    info: Box::new(info),
                    fields: PullFields {
                        remote,
                        branch,
                        how,
                        auto_stash,
                    },
                    auto_stash_follows: AutoStashFollows::Config,
                };
                (" Pull ", "pull", UserEvent::Pull, kind)
            }
            RemoteAction::Push => {
                if info.branches.is_empty() {
                    return Err("No local branches to push".into());
                }
                let current = current.unwrap_or_default();
                let local_branch = form.pick("Branch", info.branches.clone(), &current);
                let remote = form.pick("To remote", info.remotes.clone(), "");
                let remote_branch = form.text("As branch", "", vec![], Need::Required);
                let tags = form.check("Push all tags", false);
                let force = form.check("Force push (with lease)", false);
                let no_verify = form.check("Skip the pre-push hook (--no-verify)", false);
                let kind = DialogKind::Push {
                    info: Box::new(info),
                    fields: PushFields {
                        local_branch,
                        remote,
                        remote_branch,
                        tags,
                        force,
                        no_verify,
                    },
                };
                (" Push ", "push", UserEvent::Push, kind)
            }
        };
        let mut dialog = Self::with(title, verb, vec![], kind, form);
        dialog.trigger = Some(trigger);
        dialog.update_pull_branch(None);
        dialog.update_push_remote();
        Ok(dialog)
    }

    // Sets a fetch to the remote `from`, a push to the branch, else leaves it as it is.
    pub fn set_to(mut self, from: &RemoteFrom) -> Self {
        match (&self.kind, from) {
            (DialogKind::Fetch { remote, .. }, RemoteFrom::Remote(name)) => {
                let remote = *remote;
                self.choose(remote, name);
                self.update_prune();
            }
            (DialogKind::Push { fields, .. }, RemoteFrom::Branch(name)) => {
                let branch = fields.local_branch;
                self.choose(branch, name);
                self.update_push_remote();
            }
            _ => {}
        }
        self
    }

    // The pull popup, for a push refused as `to` has commits the branch hasn't.
    pub fn pull_refused(info: RemoteInfo, to: &PushTo) -> Result<Self, String> {
        let mut dialog = Self::remote(RemoteAction::Pull, info)?;
        let DialogKind::Pull { fields, .. } = &dialog.kind else {
            unreachable!("made for a pull")
        };
        let (remote, branch) = (fields.remote, fields.branch);
        dialog.choose(remote, &to.remote);
        dialog.update_pull_branch(None);
        dialog.choose(branch, to.target_name());
        dialog.intro = vec![format!(
            "{} has commits {} hasn't, pull them to push",
            to.label(),
            to.branch
        )];
        Ok(dialog)
    }

    // Pushes as `task` did over `commits`, those the branch never had: only while the remote branch
    // is still at the one shown, so nothing pushed meanwhile goes unseen.
    pub fn push_over(to: &PushTo, commits: PushCommits, mut task: GitTask) -> Self {
        let label = to.label();
        let tip = commits.remote_tip.as_ref().map_or("", CommitHash::as_str);
        for push in &mut task.commands {
            push.args.retain(|arg| !FORCE.contains(&arg.as_str()));
            let lease = format!("{}={}:{tip}", FORCE[0], to.target);
            push.args.insert(0, lease);
        }
        let intro = match commits.removed.len() {
            0 => vec![format!(
                "{label} has other versions of commits of {}, never in it",
                to.branch
            )],
            n => {
                let heading = format!("{label} has {} {} never had:", count_commits(n), to.branch);
                let listed = capped(commits.removed, MAX_LISTED);
                let lines = listed.iter().map(|line| format!("  {line}"));
                std::iter::once(heading).chain(lines).collect()
            }
        };
        let mut form = Form::default();
        let remove = form.check(&format!("Remove them from {label}"), false);
        let kind = DialogKind::PushOver {
            task: Box::new(task),
            label,
            remove,
        };
        Self::with(" Force push ", "push", intro, kind, form)
    }

    // Reads on another thread, which `tx` wakes the app up from, what a commit has staged by
    // mistake, or the commits of the push as its fields are now: again once they push another
    // branch or to another one.
    pub fn look_up(&mut self, path: &std::path::Path, tx: impl Fn() -> Sender) {
        if let DialogKind::Commit { preview, risks, .. } = &mut self.kind {
            let read = || {
                let (path, base) = (path.to_path_buf(), preview.base.clone());
                let read = move |cancel: &Cancel| StagedRisks::of(&path, base.as_deref(), cancel);
                LookedUp::Reading(Job::read(tx(), read))
            };
            risks.get_or_insert_with(read).poll();
            return;
        }
        let DialogKind::Push { fields, .. } = &self.kind else {
            return;
        };
        let to = self.push_to(fields);
        match &mut self.push {
            Some(lookup) if lookup.to == to => lookup.commits.poll(),
            push => {
                let (path, looked_up) = (path.to_path_buf(), to.clone());
                let job = Job::read(tx(), move |cancel| looked_up.commits(&path, cancel));
                *push = Some(PushLookup {
                    to,
                    commits: LookedUp::Reading(job),
                });
            }
        }
    }

    #[cfg(test)]
    pub fn is_looking_up(&self) -> bool {
        if let DialogKind::Commit { risks, .. } = &self.kind {
            return !matches!(risks, Some(LookedUp::Read(_)));
        }
        matches!(
            &self.push,
            Some(PushLookup {
                commits: LookedUp::Reading(_),
                ..
            })
        )
    }

    // What the push brings, and what it removes or is refused for, as a warning; none of it until
    // read, see `look_up`.
    fn push_lines(&self) -> Option<(Vec<String>, Option<String>)> {
        let PushLookup { to, commits } = self.push.as_ref()?;
        let LookedUp::Read(Some(commits)) = commits else {
            return None;
        };
        let label = to.label();
        let mut lines = match (commits.ahead, commits.behind) {
            (0, 0) if commits.remote_tip.is_some() => {
                vec![format!("Nothing to push, {label} is up to date")]
            }
            (n, _) => vec![format!("{} to push", count_commits(n))],
        };
        lines.extend(commits.first.iter().map(|commit| format!("  {commit}")));
        if commits.ahead > SHOWN_COMMITS {
            lines.push(format!("  … and {} more", commits.ahead - SHOWN_COMMITS));
        }
        let warning = match (to.force, commits.behind, commits.removed.len()) {
            (_, 0, _) | (true, _, 0) => None,
            (true, _, n) => {
                let removed = capped(commits.removed.clone(), SHOWN_COMMITS);
                let lines = removed.iter().map(|commit| format!("  {commit}"));
                let heading = format!("Removes {} from {label}:", count_commits(n));
                let warning: Vec<String> = std::iter::once(heading).chain(lines).collect();
                Some(warning.join("\n"))
            }
            (false, n, _) => Some(format!(
                "{label} has {} {} hasn't, pull first.",
                count_commits(n),
                to.branch
            )),
        };
        Some((lines, warning))
    }

    // Chooses `value`, when it is an option.
    fn choose(&mut self, pick: Pick, value: &str) {
        self.task.take();
        if let Field::Choice { options, index } = &mut self.fields[pick.0].1 {
            *index = options.iter().position(|o| o == value).or(*index);
        }
    }

    fn fetch_command(
        &self,
        pruned: &[String],
        remote: Pick,
        prune: Check,
    ) -> Result<GitTask, String> {
        let remote = self.pick_value(remote);
        // said where the checkbox isn't what the config does anyway
        let mut args = match (self.checked(prune), pruned.contains(&remote)) {
            (true, false) => vec!["--prune"],
            (false, true) => vec!["--no-prune"],
            _ => vec![],
        };
        args.push(&remote);
        Ok(GitTask::new(
            GitCommand::Fetch,
            &args,
            format!("Fetching {remote}"),
            format!("Fetched {remote}"),
        ))
    }

    fn pull_command(&self, info: &RemoteInfo, fields: &PullFields) -> Result<GitTask, String> {
        let remote = self.pick_value(fields.remote);
        let branch = self.pick_value(fields.branch);
        if branch.is_empty() {
            return Err("Choose the branch to pull".into());
        }
        // in full: a tag of the same name on the remote would be pulled instead
        let branch_ref = format!("refs/heads/{branch}");
        let mut args = pull_args(self.chosen(fields.how)).to_vec();
        args.extend([
            // explicit too, so the checkbox wins over the config
            if self.checked(fields.auto_stash) {
                "--autostash"
            } else {
                "--no-autostash"
            },
            &remote,
            &branch_ref,
        ]);
        Ok(GitTask {
            // pulling merges into the checked-out branch
            branch_status: info.current_branch.clone().map(|branch| BranchStatus {
                branch,
                label: "Pulling".into(),
                short: "↓",
            }),
            ..GitTask::new(
                GitCommand::Pull,
                &args,
                format!("Pulling {remote}/{branch}"),
                format!("Pulled {remote}/{branch}"),
            )
        })
    }

    fn push_to(&self, fields: &PushFields) -> PushTo {
        // a full name typed is taken as it is, as git takes it; a short one is a branch, in full,
        // where git would push onto a tag of that name on the remote
        let typed = self.text(fields.remote_branch);
        let target = match typed.starts_with("refs/") {
            true => typed,
            false => format!("refs/heads/{typed}"),
        };
        PushTo {
            branch: self.pick_value(fields.local_branch),
            remote: self.pick_value(fields.remote),
            target,
            force: self.checked(fields.force),
        }
    }

    fn push_command(&self, info: &RemoteInfo, fields: &PushFields) -> Result<GitTask, String> {
        if self.text(fields.remote_branch).is_empty() {
            return Err("Choose a branch to push to".into());
        }
        let to = self.push_to(fields);
        let (branch, label) = (&to.branch, to.label());
        let mut args: Vec<String> = vec![];
        if to.force {
            args.extend(FORCE.map(String::from));
        }
        if self.checked(fields.tags) {
            args.push("--tags".into());
        }
        if self.checked(fields.no_verify) {
            args.push("--no-verify".into());
        }
        // a branch without an upstream tracks the branch it is pushed to
        if !info.upstreams.contains_key(branch) {
            args.push("--set-upstream".into());
        }
        args.extend([to.remote.clone(), to.refspec()]);
        let pushing = if to.force { "Force pushing" } else { "Pushing" };
        Ok(GitTask {
            commands: vec![GitCommand::Push.args(args)],
            running: format!("{pushing} {branch} to {label}"),
            done: format!("Pushed {branch} to {label}"),
            branch_status: Some(BranchStatus {
                branch: branch.clone(),
                label: pushing.into(),
                short: "↑",
            }),
            push: Some(to),
            ..Default::default()
        })
    }

    // `onto` is what git is given, `onto_label` how it is shown.
    // `auto_stash` is the default of the checkbox, from rebase.autoStash.
    pub fn rebase(
        branch: &str,
        onto: String,
        onto_label: &str,
        auto_stash: bool,
        between: Between,
    ) -> Self {
        let description = format!("Rebased {branch} onto {onto_label}");
        let intro = vec![format!("Rebase {branch} onto {onto_label}")];
        let mut form = Form::default();
        let auto_stash = form.check("Stash and reapply local changes", auto_stash);
        let between = between.branches.first().map(|first| {
            let more = match between.branches.len() {
                1 => String::new(),
                n => format!(" and {} more", n - 1),
            };
            let label = format!("Also move {first}{more} (--update-refs)");
            (form.check(&label, between.by_config), between.by_config)
        });
        let kind = DialogKind::Rebase {
            onto,
            description,
            auto_stash,
            between,
        };
        Self::with(" Rebase ", "rebase", intro, kind, form)
    }

    fn rebase_command(
        &self,
        onto: &str,
        description: &str,
        auto_stash: Check,
        between: Option<(Check, bool)>,
    ) -> Result<GitTask, String> {
        let stash = if self.checked(auto_stash) {
            "--autostash"
        } else {
            "--no-autostash"
        };
        // said only where it differs from the config, as older git doesn't know it
        let update =
            between.and_then(
                |(update, by_config)| match (self.checked(update), by_config) {
                    (true, false) => Some("--update-refs"),
                    (false, true) => Some("--no-update-refs"),
                    _ => None,
                },
            );
        let mut args = vec![stash];
        args.extend(update);
        args.push(onto);
        Ok(GitTask::new(
            GitCommand::Rebase,
            &args,
            // the first word only: a branch can be named so too
            description.replacen("Rebased", "Rebasing", 1),
            description.to_string(),
        ))
    }

    // `config` picks the default type; `can_fast_forward` as `Repository::can_fast_forward` says.
    pub fn merge(
        branch: &str,
        source: String,
        source_label: &str,
        config: MergeConfig,
        can_fast_forward: bool,
    ) -> Self {
        let description = format!("Merged {source_label} into {branch}");
        let intro = vec![format!("Merge {source_label} into {branch}")];
        let mut form = Form::default();
        let merge_type = form.choose("Type", MergeType::of(config));
        let kind = DialogKind::Merge {
            source,
            description,
            merge_type,
            config,
            can_fast_forward,
        };
        Self::with(" Merge ", "merge", intro, kind, form)
    }

    fn merge_command(
        &self,
        source: &str,
        description: &str,
        merge_type: Choose<MergeType>,
        config: MergeConfig,
    ) -> Result<GitTask, String> {
        let merge_type = self.chosen(merge_type);
        let mut args: Vec<&str> = merge_type.args().to_vec();
        for arg in merge_type.args_over(config) {
            args.push(arg);
        }
        args.push(source);
        let leaves_changes = merge_type.leaves_changes();
        let done = if leaves_changes {
            format!("{description}, commit it in local changes")
        } else {
            description.to_string()
        };
        Ok(GitTask {
            after: if leaves_changes {
                AfterTask::LocalChanges
            } else {
                AfterTask::Reload
            },
            ..GitTask::new(
                GitCommand::Merge,
                &args,
                description.replacen("Merged", "Merging", 1),
                done,
            )
        })
    }

    pub fn checkout(targets: Vec<CheckoutTarget>) -> Self {
        let options = targets.iter().map(CheckoutTarget::label).collect();
        let mut form = Form::default();
        let target = form.pick("Check out", options, "");
        let local_changes = form.choose("Local changes", LocalChanges::Keep);
        let kind = DialogKind::Checkout {
            targets,
            target,
            local_changes,
        };
        Self::with(" Checkout ", "check out", vec![], kind, form)
    }

    fn checkout_command(
        &self,
        targets: &[CheckoutTarget],
        target: Pick,
        local_changes: Choose<LocalChanges>,
    ) -> Result<GitTask, String> {
        let target = &targets[self.pick_index(target)];
        let local_changes = self.chosen(local_changes);
        let mut args = vec![];
        if local_changes == LocalChanges::Discard {
            args.push("--force".to_string());
        }
        args.extend(target.args());
        let mut commands = vec![GitCommand::Checkout.args(args)];
        // in full, a tag or a local branch can have the name of the remote branch
        if let CheckoutTarget::FastForward { remote_branch, .. } = target {
            commands.push(
                GitCommand::Merge
                    .args(["--ff-only".into(), format!("refs/remotes/{remote_branch}")]),
            );
        }
        // `--force` overwrites the untracked files too
        let forced_onto = match (local_changes, target) {
            (LocalChanges::Discard, CheckoutTarget::Branch(name)) => {
                vec![format!("refs/heads/{name}")]
            }
            (LocalChanges::Discard, CheckoutTarget::Track { remote_branch, .. }) => {
                vec![format!("refs/remotes/{remote_branch}")]
            }
            (
                LocalChanges::Discard,
                CheckoutTarget::FastForward {
                    local,
                    remote_branch,
                },
            ) => vec![
                format!("refs/heads/{local}"),
                format!("refs/remotes/{remote_branch}"),
            ],
            (LocalChanges::Discard, CheckoutTarget::Detach { revision, .. }) => {
                vec![revision.clone()]
            }
            (LocalChanges::Keep | LocalChanges::Stash, _) => vec![],
        };
        Ok(GitTask {
            commands,
            forced_onto,
            stash: local_changes == LocalChanges::Stash,
            running: format!("Checking out {}", target.label()),
            done: format!("Checked out {}", target.label()),
            ..Default::default()
        })
    }

    // `commits` are the oldest first, the order they are applied in.
    pub fn cherry_pick(branch: &str, commits: Vec<DialogCommit>) -> Self {
        let intro = commits_intro(&format!("Cherry-pick onto {branch}"), &commits);
        let mut form = Form::default();
        let commit = form.check("Commit (else edit in local changes)", true);
        let append_origin = form.check(
            "Append \"(cherry picked from commit …)\" to the messages",
            false,
        );
        let kind = DialogKind::CherryPick {
            commits,
            commit,
            append_origin,
        };
        Self::with(" Cherry-pick ", "cherry-pick", intro, kind, form)
    }

    fn cherry_pick_command(
        &self,
        commits: &[DialogCommit],
        commit: Check,
        append_origin: Check,
    ) -> Result<GitTask, String> {
        let args = self.checked(append_origin).then_some("-x");
        let words = ("Cherry-picking", "Cherry-picked");
        Ok(self.apply_commits(GitCommand::CherryPick, args, commits, commit, words))
    }

    // `base` is the commit the rebase starts after, None to rebase from the root.
    // `auto_stash` is the default of the checkbox, from rebase.autoStash.
    pub fn squash(
        branch: &str,
        commits: Vec<DialogCommit>,
        base: Option<String>,
        auto_stash: bool,
    ) -> Self {
        let intro = commits_intro(&format!("Squash into their parents, on {branch}"), &commits);
        let mut form = Form::default();
        let messages = form.choose("Messages", SquashMessages::Combine);
        let auto_stash = form.check("Stash and reapply local changes", auto_stash);
        let kind = DialogKind::Squash {
            commits,
            base,
            messages,
            auto_stash,
        };
        Self::with(" Squash ", "squash", intro, kind, form)
    }

    fn squash_command(
        &self,
        commits: &[DialogCommit],
        base: Option<&str>,
        messages: Choose<SquashMessages>,
        auto_stash: Check,
    ) -> Result<GitTask, String> {
        let auto_stash = self.checked(auto_stash);
        let action = match self.chosen(messages) {
            SquashMessages::Combine => "squash",
            SquashMessages::Fixup => "fixup",
        };
        let todo = todo_of(commits, action);
        let n = count_commits(commits.len());
        Ok(GitTask {
            running: format!("Squashing {n}"),
            done: format!("Squashed {n} into their parents"),
            uses_picks: true,
            ..GitTask::rebase_todo(base, auto_stash, &todo)
        })
    }

    // `commits` are the newest first, the order they are reverted in.
    pub fn revert(branch: &str, commits: Vec<DialogCommit>) -> Self {
        let intro = commits_intro(&format!("Revert on {branch}"), &commits);
        let mut form = Form::default();
        let commit = form.check("Commit (else edit in local changes)", true);
        let kind = DialogKind::Revert { commits, commit };
        Self::with(" Revert ", "revert", intro, kind, form)
    }

    fn revert_command(&self, commits: &[DialogCommit], commit: Check) -> Result<GitTask, String> {
        let words = ("Reverting", "Reverted");
        Ok(self.apply_commits(
            GitCommand::Revert,
            Some("--no-edit"),
            commits,
            commit,
            words,
        ))
    }

    // Cherry-picks or reverts `commits` with `option`, committing each when `commit` is checked,
    // else leaving the changes to commit on the local changes page.
    fn apply_commits(
        &self,
        command: GitCommand,
        option: Option<&str>,
        commits: &[DialogCommit],
        commit: Check,
        (running, done): (&str, &str),
    ) -> GitTask {
        let commit = self.checked(commit);
        let no_commit = (!commit).then_some("--no-commit");
        let hashes = commits.iter().map(|c| c.hash.as_str());
        let args = option.into_iter().chain(no_commit).chain(hashes);
        let n = count_commits(commits.len());
        GitTask {
            commands: vec![command.args(args)],
            running: format!("{running} {n}"),
            done: format!("{done} {n}"),
            uses_picks: true,
            after: if commit {
                AfterTask::Reload
            } else {
                AfterTask::LocalChanges
            },
            ..Default::default()
        }
    }

    // Edits `commit`: a rebase stopping at it, to amend it on the local changes page.
    pub fn edit(
        branch: &str,
        commit: DialogCommit,
        base: Option<String>,
        auto_stash: bool,
    ) -> Self {
        let intro = vec![
            format!("Edit on {branch}, amending it on the local changes page"),
            format!("  {}", commit.line),
        ];
        let mut form = Form::default();
        let auto_stash = form.check("Stash and reapply local changes", auto_stash);
        let kind = DialogKind::Edit {
            commit,
            base,
            auto_stash,
        };
        Self::with(" Edit commit ", "edit", intro, kind, form)
    }

    fn edit_command(
        &self,
        commit: &DialogCommit,
        base: Option<&str>,
        auto_stash: Check,
    ) -> Result<GitTask, String> {
        let auto_stash = self.checked(auto_stash);
        let todo = [todo_action(commit.hash.as_str(), "edit")];
        let short = commit.hash.as_short_hash();
        Ok(GitTask {
            running: format!("Stopping at {short}"),
            done: format!("Editing {short}, commit to amend it and go on"),
            after: AfterTask::LocalChanges,
            ..GitTask::rebase_todo(base, auto_stash, &todo)
        })
    }

    // `base` is the commit the rebase starts after, None to rebase from the root.
    // `behind_head` is how many commits before HEAD the one taking the place of the newest
    // dropped is, selected once they are.
    pub fn drop(
        branch: &str,
        commits: Vec<DialogCommit>,
        base: Option<String>,
        auto_stash: bool,
        behind_head: usize,
    ) -> Self {
        let intro = commits_intro(&format!("Drop from {branch}"), &commits);
        let mut form = Form::default();
        let auto_stash = form.check("Stash and reapply local changes", auto_stash);
        let kind = DialogKind::Drop {
            commits,
            base,
            auto_stash,
            behind_head,
        };
        Self::with(" Drop ", "drop", intro, kind, form)
    }

    fn drop_command(
        &self,
        commits: &[DialogCommit],
        base: Option<&str>,
        auto_stash: Check,
        behind_head: usize,
    ) -> Result<GitTask, String> {
        let auto_stash = self.checked(auto_stash);
        let todo = todo_of(commits, "drop");
        let n = count_commits(commits.len());
        Ok(GitTask {
            running: format!("Dropping {n}"),
            done: format!("Dropped {n}"),
            uses_picks: true,
            after: AfterTask::SelectBehindHead(behind_head),
            ..GitTask::rebase_todo(base, auto_stash, &todo)
        })
    }

    // A branch at a commit of the graph, which nothing else can be chosen instead of.
    pub fn create_branch_at(commit: CommitHash) -> Self {
        let from = StartPoint::Commit(commit);
        let field = Field::Fixed(from.label());
        Self::create_branch(vec![from], field, None, Tracks::SameName)
    }

    // A branch from a ref of the sidebar, or one of the local `branches` chosen instead.
    // `remotes` are the names of the remotes.
    // `tracks` is which remote branch it starts from it tracks.
    pub fn create_branch_from(
        from: NamedRef,
        branches: Vec<String>,
        remotes: &[String],
        tracks: Tracks,
    ) -> Self {
        let on_remote = match &from {
            NamedRef::RemoteBranch(name) => RemoteBranch::parse(remotes, name).map(|r| r.branch),
            _ => None,
        };
        let others: Vec<NamedRef> = branches
            .into_iter()
            .map(NamedRef::Branch)
            .filter(|branch| *branch != from)
            .collect();
        let starts: Vec<StartPoint> = std::iter::once(from)
            .chain(others)
            .map(StartPoint::Ref)
            .collect();
        let options = starts.iter().map(StartPoint::label).collect();
        let field = Field::Choice {
            options,
            index: Some(0),
        };
        Self::create_branch(starts, field, on_remote, tracks)
    }

    // `from` is the field choosing among `starts`, `on_remote` the name on its remote of the first
    // one, a remote branch.
    fn create_branch(
        starts: Vec<StartPoint>,
        from: Field,
        on_remote: Option<String>,
        tracks: Tracks,
    ) -> Self {
        let mut form = Form::default();
        let name = form.text("Name", "", vec![], Need::Required);
        let from = Pick(form.push("From", from));
        let checkout = form.check("Check it out", true);
        let kind = DialogKind::CreateBranch {
            starts,
            on_remote,
            tracks,
            name,
            from,
            checkout,
        };
        Self::with(" New branch ", "create", vec![], kind, form)
    }

    fn create_branch_command(
        &self,
        starts: &[StartPoint],
        on_remote: &Option<String>,
        tracks: Tracks,
        name: Text,
        from: Pick,
        checkout: Check,
    ) -> Result<GitTask, String> {
        // `-D` would delete the branch it starts from
        let name = self.typed_name(name, "branch")?;
        let start = &starts[self.pick_index(from)];
        let from = start.revision();
        let (command, mut args) = if self.checked(checkout) {
            (GitCommand::Checkout, vec!["-b", name.as_str(), &from])
        } else {
            (GitCommand::Branch, vec![name.as_str(), &from])
        };
        // git tracks a remote branch it starts from: one of another name, like main, would be
        // pushed to
        if tracks == Tracks::SameName
            && matches!(start, StartPoint::Ref(NamedRef::RemoteBranch(_)))
            && on_remote.as_ref() != Some(&name)
        {
            args.insert(0, "--no-track");
        }
        Ok(GitTask::new(
            command,
            &args,
            format!("Creating {name}"),
            format!("Created {name} from {}", start.label()),
        ))
    }

    // Deletes the local `branches`, each with its commit as loaded, so one moved meanwhile isn't
    // deleted: forced, as it warns about the `unmerged` ones, whose commits are on no other branch
    // and may be lost. `upstreams` are their upstreams still on their remotes, which a checkbox
    // deletes too.
    pub fn delete_branches(
        branches: Vec<(String, CommitHash)>,
        unmerged: Unmerged,
        upstreams: Vec<RemoteBranch>,
    ) -> Self {
        let names: Vec<String> = branches.iter().map(|(name, _)| name.clone()).collect();
        let intro = names_intro("Delete the branch", "Delete the branches", &names);
        let label = match upstreams.len() {
            0 => None,
            1 if names.len() == 1 => Some("Delete its upstream on the remote too"),
            _ => Some("Delete their upstreams on the remotes too"),
        };
        let mut form = Form::default();
        let also_upstreams = label.map(|label| form.check(label, false));
        let kind = DialogKind::DeleteBranches {
            branches,
            unmerged,
            upstreams,
            also_upstreams,
        };
        Self::with(" Delete branch ", "delete", intro, kind, form)
    }

    // The commands of `delete_branches`.
    fn delete_branches_command(
        &self,
        branches: &[(String, CommitHash)],
        upstreams: &[RemoteBranch],
        also_upstreams: Option<Check>,
    ) -> Result<GitTask, String> {
        let names: Vec<String> = branches.iter().map(|(name, _)| name.clone()).collect();
        let args =
            GitCommand::Branch.args(std::iter::once("-D").chain(names.iter().map(String::as_str)));
        let what = names_label("branches", &names);
        let verify = branches
            .iter()
            .map(|(name, tip)| (format!("refs/heads/{name}"), tip.clone()))
            .collect();
        let mut task = GitTask {
            commands: vec![args],
            verify,
            running: format!("Deleting {what}"),
            done: format!("Deleted {what}"),
            ..Default::default()
        };
        if also_upstreams.is_some_and(|check| self.checked(check)) {
            // the remote first: should it fail, offline say, nothing is deleted yet to retry it
            task.commands.splice(0..0, delete_on_remotes(upstreams));
            task.done = format!("Deleted {what}, also on the remote");
        }
        Ok(task)
    }

    // Branches on their remotes, as (remote, branch).
    pub fn delete_remote_branches(branches: Vec<RemoteBranch>) -> Self {
        let names: Vec<String> = branches.iter().map(ToString::to_string).collect();
        let intro = names_intro(
            "Delete from its remote the branch",
            "Delete from their remotes the branches",
            &names,
        );
        let kind = DialogKind::DeleteRemoteBranches { branches };
        Self::with(" Delete branch ", "delete", intro, kind, Form::default())
    }

    fn delete_remote_branches_command(&self, branches: &[RemoteBranch]) -> Result<GitTask, String> {
        let commands = delete_on_remotes(branches);
        let names: Vec<String> = branches.iter().map(ToString::to_string).collect();
        let what = names_label("branches", &names);
        Ok(GitTask {
            commands,
            running: format!("Deleting {what}"),
            done: format!("Deleted {what}"),
            ..Default::default()
        })
    }

    // Renames a local branch or changes its upstream, one of `remote_branches` (like
    // "origin/main") or none.
    pub fn edit_branch(name: &str, upstream: Option<String>, remote_branches: Vec<String>) -> Self {
        // the current upstream stays a choice, even when its remote branch is gone
        let mut upstreams = remote_branches;
        if let Some(upstream) = upstream.as_ref().filter(|u| !upstreams.contains(u)) {
            upstreams.insert(0, upstream.clone());
        }
        let options = std::iter::once("None".to_string())
            .chain(upstreams.iter().cloned())
            .collect();
        let index = upstream
            .as_ref()
            .and_then(|u| upstreams.iter().position(|o| o == u))
            .map_or(Some(0), |i| Some(i + 1));
        let mut form = Form::default();
        let new_name = form.text("Name", name, vec![], Need::Required);
        let new_upstream = Pick(form.push("Upstream", Field::Choice { options, index }));
        let kind = DialogKind::EditBranch {
            name: name.to_string(),
            upstream,
            upstreams,
            new_name,
            new_upstream,
        };
        Self::with(" Edit branch ", "save", vec![], kind, form)
    }

    fn edit_branch_command(
        &self,
        name: &str,
        upstream: &Option<String>,
        upstreams: &[String],
        new_name: Text,
        new_upstream: Pick,
    ) -> Result<GitTask, String> {
        // the first choice is None
        let new_upstream = self
            .pick_index(new_upstream)
            .checked_sub(1)
            .map(|i| upstreams[i].clone());
        // `-f` would overwrite the branch with the current one
        let new_name = self.typed_name(new_name, "branch")?;
        let mut commands = vec![];
        if new_name != *name {
            commands.push(GitCommand::Branch.args(["-m", name, &new_name]));
        }
        if new_upstream != *upstream {
            let upstream_arg = match new_upstream {
                None => "--unset-upstream".to_string(),
                // in full: a local branch named like the remote branch would be ambiguous
                Some(new_upstream) => format!("--set-upstream-to=refs/remotes/{new_upstream}"),
            };
            commands.push(GitCommand::Branch.args([upstream_arg, new_name.clone()]));
        }
        if commands.is_empty() {
            return Err("Change the name or the upstream".into());
        }
        Ok(GitTask {
            commands,
            running: format!("Saving {new_name}"),
            done: format!("Saved {new_name}"),
            ..Default::default()
        })
    }

    // Renames a remote or changes its URL.
    pub fn edit_remote(name: &str, url: &str) -> Self {
        let mut form = Form::default();
        let fields = RemoteFields::new(&mut form, name, url);
        let kind = DialogKind::EditRemote {
            name: name.to_string(),
            url: url.to_string(),
            fields,
        };
        Self::with(" Edit remote ", "save", vec![], kind, form)
    }

    fn edit_remote_command(
        &self,
        name: &str,
        url: &str,
        fields: RemoteFields,
    ) -> Result<GitTask, String> {
        let new = self.remote_values(fields)?;
        let mut commands = vec![];
        if new.name != *name {
            commands.push(GitCommand::Remote.args(["rename", name, &new.name]));
        }
        if new.url != *url {
            commands.push(GitCommand::Remote.args(["set-url", &new.name, &new.url]));
        }
        if commands.is_empty() {
            return Err("Change the name or the URL".into());
        }
        Ok(GitTask {
            commands,
            running: format!("Saving {}", new.name),
            done: format!("Saved {}", new.name),
            ..Default::default()
        })
    }

    // A new remote, fetched once added, like lazygit.
    pub fn add_remote() -> Self {
        let mut form = Form::default();
        let kind = DialogKind::AddRemote(RemoteFields::new(&mut form, "", ""));
        Self::with(" New remote ", "add", vec![], kind, form)
    }

    fn add_remote_command(&self, fields: RemoteFields) -> Result<GitTask, String> {
        let RemoteValues { name, url } = self.remote_values(fields)?;
        Ok(GitTask {
            commands: vec![
                GitCommand::Remote.args(["add", &name, &url]),
                GitCommand::Fetch.args([&name]),
            ],
            running: format!("Adding {name}"),
            done: format!("Added and fetched {name}"),
            ..Default::default()
        })
    }

    // The name and URL typed for a remote.
    fn remote_values(&self, fields: RemoteFields) -> Result<RemoteValues, String> {
        let name = self.text(fields.name);
        let url = self.text(fields.url);
        if name.is_empty() || url.is_empty() {
            return Err("Type a name and a URL for the remote".into());
        }
        // git would read it as an option, printing its usage instead of saying what is wrong
        if name.starts_with('-') || url.starts_with('-') {
            return Err("A remote name or URL can't start with -".into());
        }
        Ok(RemoteValues { name, url })
    }

    // A tag at `at`, annotated when it has a message; one is required where git signs every tag
    // (`tag.gpgSign`), as it only signs those with a message.
    pub fn create_tag(at: StartPoint, message: Need) -> Self {
        let mut form = Form::default();
        let name = form.text("Name", "", vec![], Need::Required);
        let message = form.text("Message", "", vec![], message);
        // where the cursor is, nothing else to choose
        form.fixed("At", at.label());
        let kind = DialogKind::CreateTag { at, name, message };
        Self::with(" New tag ", "create", vec![], kind, form)
    }

    fn create_tag_command(
        &self,
        at: &StartPoint,
        name: Text,
        message: Text,
    ) -> Result<GitTask, String> {
        // `-d` would delete the tag it is made at
        let name = self.typed_name(name, "tag")?;
        let required = matches!(
            self.fields[message.0].1,
            Field::Text {
                need: Need::Required,
                ..
            }
        );
        let message = self.text(message);
        let (label, at) = (at.label(), at.revision());
        let mut args = match message.as_str() {
            "" if required => {
                return Err("tag.gpgSign is set, and git signs only tags with a message.".into())
            }
            "" => vec![],
            message => vec!["-a", "-m", message],
        };
        args.extend([name.as_str(), &at]);
        Ok(GitTask::new(
            GitCommand::Tag,
            &args,
            format!("Tagging {label} {name}"),
            format!("Tagged {label} {name}"),
        ))
    }

    // Removes a remote, and its remote branches from this repository.
    pub fn remove_remote(name: &str) -> Self {
        let intro = vec![format!("Remove the remote {name}")];
        let kind = DialogKind::RemoveRemote {
            name: name.to_string(),
        };
        Self::with(" Remove remote ", "remove", intro, kind, Form::default())
    }

    // `remote` is where they may be deleted too, when there are remotes.
    pub fn delete_tags(names: Vec<String>, remote: Option<String>) -> Self {
        let intro = names_intro("Delete the tag", "Delete the tags", &names);
        let mut form = Form::default();
        // named, as it may not be the remote meant
        let remote = remote.map(|remote| {
            let check = form.check(&format!("Delete them from {remote} too"), false);
            (remote, check)
        });
        let kind = DialogKind::DeleteTags { names, remote };
        Self::with(" Delete tag ", "delete", intro, kind, form)
    }

    fn delete_tags_command(
        &self,
        names: &[String],
        remote: &Option<(String, Check)>,
    ) -> Result<GitTask, String> {
        let mut args = vec!["-d".to_string()];
        args.extend(names.iter().cloned());
        let what = names_label("tags", names);
        let mut task = GitTask {
            commands: vec![GitCommand::Tag.args(args)],
            running: format!("Deleting {what}"),
            done: format!("Deleted {what}"),
            ..Default::default()
        };
        let remote = remote.as_ref().filter(|(_, check)| self.checked(*check));
        if let Some((remote, _)) = remote {
            let mut push = vec![remote.to_string(), "--delete".into()];
            push.extend(names.iter().map(|name| format!("refs/tags/{name}")));
            // the remote first: should it fail, offline say, nothing is deleted yet to retry it
            task.commands.insert(0, GitCommand::Push.args(push));
            task.done = format!("Deleted {what}, also from {remote}");
        }
        Ok(task)
    }

    // `name` is like "stash@{0}", `message` what it says.
    // `target` is its commit as loaded, which `name` must still be, see `GitTask::verify`.
    // `index_by_config` is whether git restores what was staged so by itself (`stash.index`).
    pub fn apply_stash(
        name: &str,
        message: &str,
        target: CommitHash,
        index_by_config: bool,
    ) -> Self {
        let intro = vec![format!("Apply {name}"), format!("  {message}")];
        let mut form = Form::default();
        let index = form.check("Restore what was staged as staged", index_by_config);
        let pop = form.check("Drop it once applied (pop)", false);
        let kind = DialogKind::ApplyStash {
            name: name.to_string(),
            target,
            index,
            index_by_config,
            pop,
        };
        Self::with(" Apply stash ", "apply", intro, kind, form)
    }

    fn apply_stash_command(
        &self,
        name: &str,
        target: &CommitHash,
        index: Check,
        index_by_config: bool,
        pop: Check,
    ) -> Result<GitTask, String> {
        // popping drops it once applied, git keeps it when it stops on conflicts
        let pop = self.checked(pop);
        let mut args = vec![if pop { "pop" } else { "apply" }];
        // said where the checkbox isn't what the config does anyway
        match (self.checked(index), index_by_config) {
            (true, false) => args.push("--index"),
            (false, true) => args.push("--no-index"),
            _ => {}
        }
        args.push(name);
        let (running, done) = if pop {
            (
                format!("Popping {name}"),
                format!("Applied and dropped {name}"),
            )
        } else {
            (format!("Applying {name}"), format!("Applied {name}"))
        };
        Ok(GitTask {
            after: AfterTask::LocalChanges,
            // a stash pushed meanwhile makes `name` another one
            verify: vec![(name.to_string(), target.clone())],
            ..GitTask::new(GitCommand::Stash, &args, running, done)
        })
    }

    pub fn drop_stashes(stashes: Vec<Stash>) -> Self {
        let lines: Vec<String> = stashes
            .iter()
            .map(|s| format!("{} {}", s.name, s.message))
            .collect();
        let intro = names_intro("Drop", "Drop the stashes", &lines);
        let kind = DialogKind::DropStashes { stashes };
        Self::with(" Drop stash ", "drop", intro, kind, Form::default())
    }

    fn drop_stashes_command(&self, stashes: &[Stash]) -> Result<GitTask, String> {
        // the newest first would renumber the older ones, so the oldest go first
        let mut stashes = stashes.to_vec();
        stashes.sort_by_key(|stash| std::cmp::Reverse(stash.index()));
        let verify = stashes
            .iter()
            .map(|s| (s.name.clone(), s.target.clone()))
            .collect();
        let names: Vec<String> = stashes.into_iter().map(|s| s.name).collect();
        let what = names_label("stashes", &names);
        let commands = names
            .iter()
            .map(|name| GitCommand::Stash.args(["drop", name]));
        Ok(GitTask {
            commands: commands.collect(),
            running: format!("Dropping {what}"),
            done: format!("Dropped {what}"),
            verify,
            ..Default::default()
        })
    }

    // Confirms opening a link in the browser, choosing it when there are several; or which to copy.
    pub fn open_link(links: Vec<PageLink>, action: LinkAction) -> Self {
        let (title, verb, trigger) = match action {
            LinkAction::Copy => (" Copy link ", "copy", UserEvent::CopyLink),
            LinkAction::Open => (" Open in browser ", "open", UserEvent::OpenInBrowser),
        };
        // the links of each remote; a remote's host may have fewer pages, like none for pull
        // requests, see `browse::links`, so every page any has is offered
        let links: Vec<Vec<PageLink>> = links
            .chunk_by(|a, b| a.remote == b.remote)
            .map(<[PageLink]>::to_vec)
            .collect();
        let remotes: Vec<String> = links.iter().map(|pages| pages[0].remote.clone()).collect();
        let mut pages: Vec<String> = Vec::new();
        for link in links.iter().flatten() {
            if !pages.contains(&link.page) {
                pages.push(link.page.clone());
            }
        }
        let mut form = Form::default();
        let remote = (remotes.len() > 1).then(|| form.pick("Remote", remotes, ""));
        let page = (pages.len() > 1).then(|| form.pick("Page", pages, ""));
        let kind = DialogKind::OpenLink {
            links,
            action,
            remote,
            page,
        };
        let mut dialog = Self::with(title, verb, vec![], kind, form);
        dialog.trigger = Some(trigger);
        dialog
    }

    // Chooses among the parents of a merge, or the children of a commit, to go to; `trigger` is
    // the key asking for them.
    pub fn go_to(commits: Vec<DialogCommit>, trigger: UserEvent) -> Self {
        let (title, label) = match trigger {
            UserEvent::GoToParent => (" Go to parent ", "Parent"),
            _ => (" Go to child ", "Child"),
        };
        let hashes = commits.iter().map(|c| c.hash.as_short_hash().to_string());
        let mut form = Form::default();
        let to = form.pick(label, hashes.collect(), "");
        let kind = DialogKind::GoTo { commits, to };
        let mut dialog = Self::with(title, "go", vec![], kind, form);
        dialog.trigger = Some(trigger);
        dialog
    }

    pub fn reset(branch: &str, commit: DialogCommit, head: Option<CommitHash>) -> Self {
        let intro = vec![format!("Reset {branch} to"), format!("  {}", commit.line)];
        let mut form = Form::default();
        let mode = form.choose("Mode", ResetMode::Mixed);
        let kind = DialogKind::Reset {
            commit,
            branch: branch.to_string(),
            head,
            mode,
        };
        Self::with(" Reset ", "reset", intro, kind, form)
    }

    fn reset_command(
        &self,
        commit: &DialogCommit,
        branch: &str,
        head: Option<&CommitHash>,
        mode: Choose<ResetMode>,
    ) -> Result<GitTask, String> {
        let mode = self.chosen(mode).flag();
        let short = commit.hash.as_short_hash();
        Ok(GitTask {
            // a commit made meanwhile would be dropped
            verify: head
                .map(|head| ("HEAD".into(), head.clone()))
                .into_iter()
                .collect(),
            ..GitTask::new(
                GitCommand::Reset,
                &[mode, commit.hash.as_str()],
                format!("Resetting {branch} to {short}"),
                format!("Reset {branch} to {short}"),
            )
        })
    }

    // Resets files `commit` changed, in the index and the working tree, to how the commit left
    // them or how they were before it.
    pub fn reset_files(commit: DialogCommit, changes: Vec<FileChange>) -> Self {
        let paths: Vec<&str> = changes.iter().map(FileChange::path).collect();
        let intro = if let [path] = paths.as_slice() {
            vec![format!("Reset {path} to"), format!("  {}", commit.line)]
        } else {
            let mut intro = vec![
                format!("Reset {} files to", paths.len()),
                format!("  {}", commit.line),
            ];
            let listed: Vec<String> = paths.iter().map(|path| (*path).to_string()).collect();
            intro.extend(
                capped(listed, MAX_LISTED)
                    .iter()
                    .map(|path| format!("  {path}")),
            );
            intro
        };
        let mut form = Form::default();
        let state = form.choose("State", FileState::AtCommit);
        let kind = DialogKind::ResetFile {
            commit,
            changes,
            state,
        };
        Self::with(" Reset files ", "reset", intro, kind, form)
    }

    fn reset_file_command(
        &self,
        commit: &DialogCommit,
        changes: &[FileChange],
        state: Choose<FileState>,
    ) -> Result<GitTask, String> {
        use FileChange::*;
        use FileState::*;
        let state = self.chosen(state);
        let source = match state {
            AtCommit => commit.hash.as_str().to_string(),
            BeforeCommit => format!("{}^", commit.hash.as_str()),
        };
        // the paths the files have then, and those they don't, removed: before the commit added
        // one, after it deleted one, and either name of a renamed file
        let (mut present, mut absent): (Vec<&str>, Vec<&str>) = (vec![], vec![]);
        for change in changes {
            match (change, state) {
                (Modify { path }, _)
                | (Add { path }, AtCommit)
                | (Delete { path }, BeforeCommit) => present.push(path),
                (Add { path }, BeforeCommit) | (Delete { path }, AtCommit) => absent.push(path),
                (Move { from, to }, AtCommit) => (present.push(to), absent.push(from)).0,
                (Move { from, to }, BeforeCommit) => (present.push(from), absent.push(to)).0,
            }
        }
        // all removed, then all restored: a path a rename leaves and another change brings back
        // is there in the end
        let rm = ["-q", "-f", "--ignore-unmatch"];
        let restore = ["--source", source.as_str(), "--staged", "--worktree"];
        let mut commands = GitCommand::Rm.on_paths(&rm, &absent);
        commands.extend(GitCommand::Restore.on_paths(&restore, &present));
        let at = match state {
            AtCommit => "at",
            BeforeCommit => "before",
        };
        let short = commit.hash.as_short_hash();
        let (running, done) = if let [change] = changes {
            let name = change.path();
            (
                format!("Resetting {name}"),
                format!("Reset {name} to {at} {short}"),
            )
        } else {
            let count = changes.len();
            (
                format!("Resetting {count} files"),
                format!("Reset {count} files to {at} {short}"),
            )
        };
        Ok(GitTask {
            commands,
            running,
            done,
            after: AfterTask::KeepView,
            ..Default::default()
        })
    }

    // The name typed for a `what`, like a branch: there is one, which git won't read as an option.
    fn typed_name(&self, name: Text, what: &str) -> Result<String, String> {
        let name = self.text(name);
        if name.is_empty() {
            return Err(format!("Type a name for the {what}"));
        }
        if name.starts_with('-') {
            return Err(format!("A {what} name can't start with -"));
        }
        Ok(name)
    }

    fn checked(&self, check: Check) -> bool {
        matches!(self.fields[check.0].1, Field::Check(true))
    }

    fn text(&self, text: Text) -> String {
        match &self.fields[text.0].1 {
            Field::Text { input, .. } => input.value().trim().to_string(),
            _ => unreachable!("a text handle is made for a text field"),
        }
    }

    // The option chosen, 0 for a value that can't change.
    fn pick_index(&self, pick: Pick) -> usize {
        match &self.fields[pick.0].1 {
            Field::Choice { index, .. } => index.unwrap_or(0),
            _ => 0,
        }
    }

    fn pick_value(&self, pick: Pick) -> String {
        match &self.fields[pick.0].1 {
            Field::Choice { options, index } => index
                .and_then(|index| options.get(index))
                .cloned()
                .unwrap_or_default(),
            Field::Fixed(value) => value.clone(),
            _ => unreachable!("a pick handle is made for a choice"),
        }
    }

    fn chosen<C: Choice>(&self, choose: Choose<C>) -> C {
        C::ALL[self.pick_index(Pick(choose.0))]
    }

    // The branch to pull from the chosen remote: the one chosen before when the remote has it too,
    // else the upstream of the current branch, else none: any other is only a guess to merge.
    fn update_pull_branch(&mut self, previous: Option<String>) {
        let DialogKind::Pull { info, fields, .. } = &self.kind else {
            return;
        };
        let remote = self.pick_value(fields.remote);
        let options = info
            .remote_branches
            .get(&remote)
            .cloned()
            .unwrap_or_default();
        let upstream = info
            .current_branch
            .as_ref()
            .and_then(|branch| info.upstreams.get(branch))
            .filter(|upstream| upstream.remote == remote)
            .map(|upstream| upstream.branch.clone());
        let index_of = |branch: String| options.iter().position(|o| *o == branch);
        let index = previous
            .and_then(index_of)
            .or_else(|| upstream.and_then(index_of));
        let branch = fields.branch;
        self.fields[branch.0].1 = Field::Choice { options, index };
    }

    // Pruning follows the config of the remote chosen.
    fn update_prune(&mut self) {
        let DialogKind::Fetch {
            pruned,
            remote,
            prune,
        } = &self.kind
        else {
            return;
        };
        let (prune, checked) = (*prune, pruned.contains(&self.pick_value(*remote)));
        self.fields[prune.0].1 = Field::Check(checked);
    }

    // Stashing follows the config of how it pulls, until it is changed.
    fn update_pull_auto_stash(&mut self) {
        let DialogKind::Pull {
            info,
            fields,
            auto_stash_follows: AutoStashFollows::Config,
        } = &self.kind
        else {
            return;
        };
        let default = info.auto_stash(self.chosen(fields.how));
        let auto_stash = fields.auto_stash;
        self.fields[auto_stash.0].1 = Field::Check(default);
    }

    // The remote to push the chosen branch to, then the branch on it.
    fn update_push_remote(&mut self) {
        let DialogKind::Push { info, fields } = &self.kind else {
            return;
        };
        let branch = self.pick_value(fields.local_branch);
        let remote = info.push_remote(&branch).cloned().unwrap_or_default();
        if let Field::Choice { options, index } = &mut self.fields[fields.remote.0].1 {
            *index = options.iter().position(|o| *o == remote).or(Some(0));
        }
        self.update_push_remote_branch();
    }

    // The upstream branch when pushing to the upstream remote, unless `push.default` is "current",
    // else the same name.
    fn update_push_remote_branch(&mut self) {
        let DialogKind::Push { info, fields } = &self.kind else {
            return;
        };
        let branch = self.pick_value(fields.local_branch);
        let remote = self.pick_value(fields.remote);
        let value = info
            .upstreams
            .get(&branch)
            .filter(|upstream| upstream.remote == remote && !info.pushes_same_name)
            .map(|upstream| upstream.branch.clone())
            .unwrap_or_else(|| branch.clone());
        let options = info
            .remote_branches
            .get(&remote)
            .cloned()
            .unwrap_or_default();
        let remote_branch = fields.remote_branch;
        self.fields[remote_branch.0].1 = Field::text(&value, options, Need::Required);
    }

    // Whether the field at `index` is a branch name, where a space is typed as `-`.
    fn is_branch_name(&self, index: usize) -> bool {
        let name = match &self.kind {
            DialogKind::CreateBranch { name, .. } => *name,
            DialogKind::EditBranch { new_name, .. } => *new_name,
            DialogKind::Push { fields, .. } => fields.remote_branch,
            _ => return false,
        };
        name.0 == index
    }

    // `event` is what the key is bound to, keys are typed as they are while editing a text field.
    pub fn handle_key(&mut self, event: Option<UserEvent>, key: KeyEvent) -> DialogOutcome {
        if self.editing {
            match key.code {
                // on to the next required field still empty, if any
                KeyCode::Enter => match self.missing_field() {
                    Some(index) => self.selected = index,
                    None => self.editing = false,
                },
                KeyCode::Esc => self.editing = false,
                _ => {
                    // a branch name has no spaces in git: they show as `-` as they are typed
                    let dashes = self.is_branch_name(self.selected);
                    if let Field::Text { input, .. } = &mut self.fields[self.selected].1 {
                        input.handle_event(&Event::Key(typed_key(key, dashes)));
                        self.task.take();
                    }
                }
            }
            return DialogOutcome::None;
        }
        let len = self.fields.len().max(1);
        // the key that opened the popup confirms it, like enter
        let event = if event.is_some() && event == self.trigger {
            Some(UserEvent::Confirm)
        } else {
            event
        };
        if event.is_some_and(|event| self.files_event(event)) {
            return DialogOutcome::None;
        }
        match event {
            // the filter of the files first, as in every file tree
            Some(UserEvent::Cancel) if self.files_filter().is_some() => {
                if let Some(files) = self.selected_files() {
                    files.filter(None, SearchOptions::default());
                }
                DialogOutcome::None
            }
            Some(UserEvent::Cancel) => DialogOutcome::Close,
            Some(UserEvent::Search) => {
                if let Some(files) = self.selected_files() {
                    // a filter goes from no row, see `TreeQuery::step_from`
                    files.query.start_filter(files.tree.filter());
                }
                DialogOutcome::None
            }
            Some(UserEvent::Quit) => DialogOutcome::Quit,
            // the fields go around
            Some(
                event @ (UserEvent::NavigateDown
                | UserEvent::SelectDown
                | UserEvent::NavigateUp
                | UserEvent::SelectUp),
            ) => {
                let down = matches!(event, UserEvent::NavigateDown | UserEvent::SelectDown);
                let toward = if down { Toward::Next } else { Toward::Previous };
                self.selected = toward.around(Some(self.selected), len);
                self.enter_files(toward);
                DialogOutcome::None
            }
            Some(event @ (UserEvent::NavigateRight | UserEvent::NavigateLeft)) => {
                self.change(Toward::of(event, UserEvent::NavigateRight));
                DialogOutcome::None
            }
            Some(UserEvent::DialogEdit) => {
                self.editing = self.can_edit();
                DialogOutcome::None
            }
            // toggles when the field can be, else types into it
            Some(UserEvent::Select) => {
                if self.can_toggle() {
                    self.change(Toward::Next);
                } else {
                    self.editing = self.can_edit();
                }
                DialogOutcome::None
            }
            // nothing until its conflicts are checked, see `can_run`
            Some(UserEvent::Confirm) if self.is_checking_conflicts() => DialogOutcome::None,
            // a required field still empty is typed into, or chosen, first
            Some(UserEvent::Confirm) => match self.missing_field() {
                Some(index) => {
                    self.selected = index;
                    self.editing = self.can_edit();
                    DialogOutcome::None
                }
                None => self.run(),
            },
            _ => DialogOutcome::None,
        }
    }

    // Whether confirming runs the command: no required field is empty, the fields make one and
    // its conflicts are checked, so the warning shows before it runs.
    pub fn can_run(&self) -> bool {
        self.missing_field().is_none()
            && !self.is_checking_conflicts()
            && !self.with_command(|task| matches!(task, Some(Err(_))))
    }

    // `f` of the command, see `task`.
    fn with_command<R>(&self, f: impl FnOnce(Option<&Result<GitTask, String>>) -> R) -> R {
        let mut task = self.task.borrow_mut();
        f(task
            .get_or_insert_with(|| Box::new(self.command()))
            .as_ref()
            .as_ref())
    }

    // A click on `hit`, `column` cells into it and on its `row`, which stops typing first: the
    // buttons close or run the popup, Confirm only once it can run. Else it selects the field: a
    // chevron changes it, a checkbox or a row of the files toggles, and a text field is typed in,
    // the caret at the click on its text.
    pub fn click(&mut self, hit: DialogHit, column: usize, row: Option<usize>) -> DialogOutcome {
        self.editing = false;
        let index = match hit {
            DialogHit::Cancel => return DialogOutcome::Close,
            DialogHit::Confirm if self.can_run() => return self.run(),
            DialogHit::Confirm => return DialogOutcome::None,
            DialogHit::Field(index)
            | DialogHit::Arrow(index, _)
            | DialogHit::Text(index)
            | DialogHit::Files(index) => index,
        };
        if index >= self.fields.len() {
            return DialogOutcome::None;
        }
        self.selected = index;
        if let (DialogHit::Files(_), Some(row)) = (hit, row) {
            if let Some(files) = self.selected_files() {
                files.tree.select_index(row);
            }
            self.files_event(UserEvent::Select);
            return DialogOutcome::None;
        }
        match (hit, &mut self.fields[index].1) {
            (DialogHit::Arrow(_, toward), _) => self.change(toward),
            (_, Field::Check(_)) => self.change(Toward::Next),
            (_, Field::Text { input, .. }) => {
                let caret = match hit {
                    DialogHit::Text(_) => char_at(input.value(), column),
                    _ => input.value().chars().count(),
                };
                *input = input.clone().with_cursor(caret);
                self.editing = true;
            }
            _ => {}
        }
        DialogOutcome::None
    }

    // The next required field still empty, after the selected one: a name, a URL, the branch
    // to pull or to push to.
    fn missing_field(&self) -> Option<usize> {
        let len = self.fields.len();
        (1..=len)
            .map(|step| (self.selected + step) % len)
            .find(|&index| match &self.fields[index].1 {
                Field::Text {
                    input,
                    need: Need::Required,
                    ..
                } => input.value().trim().is_empty(),
                Field::Choice { index, .. } => index.is_none(),
                _ => false,
            })
    }

    // The keys of the popup and its selected field, see `Keys`.
    pub fn register_keys(k: &mut Keys<Self>) {
        use UserEvent::*;
        const RUN: &str = "Run the command (the key that opened the popup too)";
        let typing = |d: &Self| d.editing;
        let idle = |d: &Self| !d.editing;
        let next_missing = |d: &Self| d.missing_field().is_some_and(|i| i != d.selected);
        k.add(
            &[Confirm],
            "next",
            "While typing, go on to the next empty required field, else stop typing",
        )
        .when(move |d| typing(d) && next_missing(d));
        // a required field still empty keeps enter typing into it
        k.add(
            &[Confirm],
            "done typing",
            "While typing, go on to the next empty required field, else stop typing",
        )
        .when(|d| d.editing && d.missing_field().is_none());
        k.add(&[Cancel], "done typing", "While typing, stop typing")
            .when(typing);
        // space toggles the field when it can, else types into it
        k.add(
            &[Select],
            "toggle",
            "Toggle the checkbox, or go to the next option",
        )
        .when(|d| idle(d) && d.can_toggle());
        k.add(&[DialogEdit], "type", "Type into the text field")
            .when(|d| idle(d) && d.can_toggle() && d.can_edit());
        k.add(&[Select, DialogEdit], "type", "Type into the text field")
            .when(|d| idle(d) && !d.can_toggle() && d.can_edit());
        k.add(&[Confirm], "run", RUN)
            .when(idle)
            .short(|d| d.verb.to_string());
        if let Some(trigger) = k.view().and_then(|d| d.trigger) {
            k.add(&[trigger], "run", RUN)
                .when(idle)
                .short(|d| d.verb.to_string());
        }
        k.add(
            &[Cancel],
            "clear filter",
            "Clear the filter of the files, then cancel",
        )
        .when(|d| idle(d) && d.files_filter().is_some());
        k.add(&[Cancel], "cancel", "Cancel")
            .when(|d| idle(d) && d.files_filter().is_none());
        k.quiet(
            &[NavigateDown, SelectDown, NavigateUp, SelectUp],
            "Select the next/previous field",
        )
        .when(idle);
        k.quiet(&[NavigateRight, NavigateLeft], "Change the selected field")
            .when(idle);
        // the files move as every file tree does
        let files = |d: &Self| !d.editing && d.is_files_selected();
        register_moving_keys(k, files, "Move down/up");
        k.add(&[Search], "filter", "Filter the files").when(files);
        k.quiet(
            &[NavigateRight, NavigateLeft],
            "Expand/collapse the directory",
        )
        .when(files);
        k.add(
            &[ToggleTreeView],
            "tree/list",
            "Show the files in their folders, or as a list of their paths",
        )
        .when(files);
        k.quiet(&[Quit], "Quit app").when(idle);
    }

    // `options` are those of every search, which filtering the files has too.
    pub fn keys(&self, options: SearchOptions) -> KeyList {
        if self.is_typing_filter() {
            return typing_keys(options, SearchKind::Names);
        }
        let mut keys = Keys::of(self);
        Self::register_keys(&mut keys);
        keys.list()
    }

    // Whether the selected field is a checkbox, or has options to go through.
    fn can_toggle(&self) -> bool {
        match self.fields.get(self.selected) {
            Some((_, Field::Check(_) | Field::Files(_))) => true,
            // a single option is fixed, like where a branch starts from a commit
            Some((_, Field::Choice { options, index })) => options.len() > 1 || index.is_none(),
            Some((_, Field::Text { options, .. })) => !options.is_empty(),
            Some((_, Field::Fixed(_))) | None => false,
        }
    }

    fn can_edit(&self) -> bool {
        matches!(
            self.fields.get(self.selected),
            Some((_, Field::Text { .. }))
        )
    }

    fn run(&self) -> DialogOutcome {
        let event = match &self.kind {
            DialogKind::OpenLink {
                links,
                action,
                remote,
                page,
            } => match self.chosen_link(links, *remote, *page) {
                Ok(link) => AppEvent::OpenUrl {
                    url: link.url.clone(),
                    action: *action,
                },
                Err(err) => return DialogOutcome::Error(err),
            },
            DialogKind::GoTo { commits, to } => {
                AppEvent::ShowCommit(commits[self.pick_index(*to)].hash.clone())
            }
            _ => match self.command() {
                Some(Ok(task)) => AppEvent::StartTask(task.on_head(self.head.clone())),
                Some(Err(err)) => return DialogOutcome::Error(err),
                None => return DialogOutcome::None,
            },
        };
        DialogOutcome::Send(Box::new(event))
    }

    // The link on the remote and the page chosen, either the only one when it has no field.
    fn chosen_link<'l>(
        &self,
        links: &'l [Vec<PageLink>],
        remote: Option<Pick>,
        page: Option<Pick>,
    ) -> Result<&'l PageLink, String> {
        // without a field, the only remote or page
        let links = &links[remote.map_or(0, |pick| self.pick_index(pick))];
        let Some(page) = page.map(|pick| self.pick_value(pick)) else {
            return Ok(&links[0]);
        };
        links
            .iter()
            .find(|link| link.page == page)
            .ok_or_else(|| format!("{} has no {page} page", links[0].remote))
    }

    // Changes the selected field to its next or previous option, or toggles it.
    fn change(&mut self, toward: Toward) {
        self.task.take();
        // the branch to pull, kept on another remote having it too
        let previous_branch = match &self.kind {
            DialogKind::Pull { fields, .. } => Some(self.pick_value(fields.branch)),
            _ => None,
        };
        let selected = self.selected;
        let Some((_, field)) = self.fields.get_mut(selected) else {
            return;
        };
        match field {
            Field::Choice { options, index } => {
                *index = Some(toward.around(*index, options.len()));
            }
            Field::Text { input, options, .. } => {
                if options.is_empty() {
                    return;
                }
                let current = options.iter().position(|o| o == input.value().trim());
                let next = toward.around(current, options.len());
                *input = Input::new(options[next].clone());
            }
            Field::Check(checked) => *checked = !*checked,
            // see `files_event`
            Field::Fixed(_) | Field::Files(_) => {}
        }
        // the fields that follow the one changed
        match &mut self.kind {
            DialogKind::Fetch { remote, .. } if selected == remote.0 => self.update_prune(),
            DialogKind::Pull { fields, .. } if selected == fields.remote.0 => {
                self.update_pull_branch(previous_branch);
            }
            DialogKind::Pull { fields, .. } if selected == fields.how.0 => {
                self.update_pull_auto_stash();
            }
            DialogKind::Pull {
                fields,
                auto_stash_follows,
                ..
            } if selected == fields.auto_stash.0 => *auto_stash_follows = AutoStashFollows::Chosen,
            DialogKind::Push { fields, .. } if selected == fields.local_branch.0 => {
                self.update_push_remote();
            }
            DialogKind::Push { fields, .. } if selected == fields.remote.0 => {
                self.update_push_remote_branch();
            }
            _ => {}
        }
    }

    // The field whose chosen option git can't do here, and why: shown crossed out, as the config can
    // pick it.
    fn impossible(&self) -> Option<(usize, &'static str)> {
        match &self.kind {
            DialogKind::Merge {
                merge_type,
                can_fast_forward: false,
                ..
            } if self.chosen(*merge_type) == MergeType::FastForwardOnly => Some((
                merge_type.0,
                "Both have commits the other hasn't, which can't fast-forward.",
            )),
            DialogKind::Pull { info, fields, .. }
                if info.keeps_merges && self.chosen(fields.how) == PullType::Rebase =>
            {
                Some((
                    fields.how.0,
                    "rebase.rebaseMerges is set, so git keeps the merge commits.",
                ))
            }
            _ => None,
        }
    }

    // The git commands of the popup, built by the command of each kind next to its constructor;
    // None for a link or a commit, which is opened instead, see `run`.
    pub fn command(&self) -> Option<Result<GitTask, String>> {
        use DialogKind as K;
        if let Some((_, why)) = self.impossible() {
            return Some(Err(why.into()));
        }
        Some(match &self.kind {
            K::OpenLink { .. } | K::GoTo { .. } => return None,
            K::Fetch {
                pruned,
                remote,
                prune,
            } => self.fetch_command(pruned, *remote, *prune),
            K::Pull { info, fields, .. } => self.pull_command(info, fields),
            K::Push { info, fields } => self.push_command(info, fields),
            K::PushOver {
                task,
                label,
                remove,
            } => match self.checked(*remove) {
                true => Ok(*task.clone()),
                false => Err(format!("Check the box to remove them from {label}")),
            },
            K::Rebase {
                onto,
                description,
                auto_stash,
                between,
            } => self.rebase_command(onto, description, *auto_stash, *between),
            K::Merge {
                source,
                description,
                merge_type,
                config,
                ..
            } => self.merge_command(source, description, *merge_type, *config),
            K::Checkout {
                targets,
                target,
                local_changes,
            } => self.checkout_command(targets, *target, *local_changes),
            K::CherryPick {
                commits,
                commit,
                append_origin,
            } => self.cherry_pick_command(commits, *commit, *append_origin),
            K::Squash {
                commits,
                base,
                messages,
                auto_stash,
            } => self.squash_command(commits, base.as_deref(), *messages, *auto_stash),
            K::Edit {
                commit,
                base,
                auto_stash,
            } => self.edit_command(commit, base.as_deref(), *auto_stash),
            K::Drop {
                commits,
                base,
                auto_stash,
                behind_head,
            } => self.drop_command(commits, base.as_deref(), *auto_stash, *behind_head),
            K::CreateBranch {
                starts,
                on_remote,
                tracks,
                name,
                from,
                checkout,
            } => self.create_branch_command(starts, on_remote, *tracks, *name, *from, *checkout),
            K::DeleteBranches {
                branches,
                upstreams,
                also_upstreams,
                ..
            } => self.delete_branches_command(branches, upstreams, *also_upstreams),
            K::DeleteRemoteBranches { branches } => self.delete_remote_branches_command(branches),
            K::EditBranch {
                name,
                upstream,
                upstreams,
                new_name,
                new_upstream,
            } => self.edit_branch_command(name, upstream, upstreams, *new_name, *new_upstream),
            K::EditRemote { name, url, fields } => self.edit_remote_command(name, url, *fields),
            K::AddRemote(fields) => self.add_remote_command(*fields),
            K::RemoveRemote { name } => Ok(GitTask::new(
                GitCommand::Remote,
                &["remove", name],
                format!("Removing {name}"),
                format!("Removed {name}"),
            )),
            K::CreateTag { at, name, message } => self.create_tag_command(at, *name, *message),
            K::DeleteTags { names, remote } => self.delete_tags_command(names, remote),
            K::Discard { task, .. } | K::Prepared { task, .. } => Ok(*task.clone()),
            K::Commit {
                task, no_verify, ..
            } => {
                let mut task = *task.clone();
                // the commit comes first, the rebase, cherry-pick or revert it concludes after
                if let Some(commit) = task
                    .commands
                    .first_mut()
                    .filter(|_| self.checked(*no_verify))
                {
                    commit.args.push("--no-verify".into());
                }
                Ok(task)
            }
            K::Stash {
                message,
                files,
                stashed,
                hides_untracked,
            } => self.stash_command(*message, *files, stashed, *hides_untracked),
            K::ApplyStash {
                name,
                target,
                index,
                index_by_config,
                pop,
            } => self.apply_stash_command(name, target, *index, *index_by_config, *pop),
            K::DropStashes { stashes } => self.drop_stashes_command(stashes),
            K::Revert { commits, commit } => self.revert_command(commits, *commit),
            K::Reset {
                commit,
                branch,
                head,
                mode,
            } => self.reset_command(commit, branch, head.as_ref(), *mode),
            K::ResetFile {
                commit,
                changes,
                state,
            } => self.reset_file_command(commit, changes, *state),
        })
    }

    // Whether what the chosen options do loses work: the popup is red then.
    fn loses_work(&self) -> bool {
        use DialogKind as K;
        match &self.kind {
            K::Reset { mode, .. } => self.chosen(*mode) == ResetMode::Hard,
            K::Checkout { local_changes, .. } => {
                self.chosen(*local_changes) == LocalChanges::Discard
            }
            K::Push { fields, .. } => self.checked(fields.force),
            K::DeleteBranches { .. } => self.warning().is_some(),
            K::Discard { .. }
            // aborting and skipping
            | K::Prepared { .. }
            | K::PushOver { .. }
            | K::ResetFile { .. }
            | K::Drop { .. }
            | K::DeleteRemoteBranches { .. }
            | K::DropStashes { .. } => true,
            _ => false,
        }
    }

    // What the chosen options lose, shown in the warning color.
    fn warning(&self) -> Option<String> {
        let warning = match &self.kind {
            DialogKind::Reset { mode, .. } if self.chosen(*mode) == ResetMode::Hard => {
                Some("The local changes are lost.")
            }
            DialogKind::Checkout { local_changes, .. }
                if self.chosen(*local_changes) == LocalChanges::Discard =>
            {
                Some("Changes to tracked files are lost, untracked files are kept.")
            }
            DialogKind::Push { info, fields } => {
                let elsewhere = info.push_elsewhere(&self.pick_value(fields.local_branch));
                let elsewhere = elsewhere.map(|key| {
                    format!("`git push` goes to {key}, which isn't one of these remotes.")
                });
                let lost = match self.push_lines() {
                    Some((_, warning)) => warning,
                    // until they are read
                    None if self.checked(fields.force) => {
                        Some("Commits only on the remote branch are lost.".into())
                    }
                    None => None,
                };
                let warnings: Vec<String> = elsewhere.into_iter().chain(lost).collect();
                return (!warnings.is_empty()).then(|| warnings.join("\n"));
            }
            DialogKind::ResetFile { changes, .. } => Some(if changes.len() == 1 {
                "Its local changes are lost."
            } else {
                "Their local changes are lost."
            }),
            DialogKind::Squash { .. } => Some("The commits after them are rewritten too."),
            DialogKind::Drop { .. } => {
                Some("Their changes are lost, and the commits after them are rewritten.")
            }
            DialogKind::DeleteRemoteBranches { .. } => {
                Some("They are deleted on the remote, for everyone.")
            }
            DialogKind::RemoveRemote { .. } => {
                Some("Its branches here and the upstreams set to them go; the remote is untouched.")
            }
            DialogKind::DeleteBranches {
                branches,
                unmerged,
                upstreams,
                also_upstreams,
            } => {
                let with_upstreams = also_upstreams.is_some_and(|c| self.checked(c));
                let unmerged = match with_upstreams {
                    true => &unmerged.with_upstreams,
                    false => &unmerged.locally,
                };
                let unmerged = match (branches.len(), unmerged.as_slice()) {
                    (_, []) => None,
                    (1, _) => Some("Its commits on no other branch are lost.".into()),
                    (_, [one]) => {
                        Some(format!("The commits of {one} on no other branch are lost."))
                    }
                    (_, more) => Some(format!(
                        "The commits of {} on no other branch are lost.",
                        more.join(", ")
                    )),
                };
                // the upstream may be another branch, like main
                let remote = with_upstreams.then(|| {
                    let names: Vec<String> = upstreams.iter().map(ToString::to_string).collect();
                    format!("Deletes {} for everyone.", names.join(", "))
                });
                // the remote first, which can't be undone here
                let warnings: Vec<String> = remote.into_iter().chain(unmerged).collect();
                return (!warnings.is_empty()).then(|| warnings.join("\n"));
            }
            DialogKind::DropStashes { .. } => Some("The stashed changes are lost."),
            // stashed with no paths, see `stash_command`
            DialogKind::Stash { files, .. } => match &self.fields[files.0].1 {
                Field::Files(field) if field.checked.len() == field.checked.total() => {
                    Some("All changes, those made since this opened too.")
                }
                _ => None,
            },
            DialogKind::Discard { .. } => Some("The changes are lost."),
            DialogKind::Prepared { warning, .. } => Some(*warning),
            DialogKind::Commit { preview, risks, .. } => {
                let rewrites = preview.kind.amends();
                let rewrites = rewrites.then(|| "The last commit is rewritten.".to_string());
                let detached = preview.kind.is_on_no_branch().then(|| {
                    "No branch is checked out: the commit is lost once one is, unless a branch is made at it.".to_string()
                });
                let risks = match risks {
                    Some(LookedUp::Read(risks)) => risks.warnings(),
                    _ => vec![],
                };
                let warnings: Vec<String> =
                    rewrites.into_iter().chain(detached).chain(risks).collect();
                return (!warnings.is_empty()).then(|| warnings.join("\n"));
            }
            _ => None,
        };
        warning.map(String::from)
    }

    // The git commands it will run, under the fields.
    fn summary(&self) -> String {
        if let DialogKind::OpenLink {
            links,
            remote,
            page,
            ..
        } = &self.kind
        {
            return match self.chosen_link(links, *remote, *page) {
                Ok(link) => link.url.clone(),
                Err(err) => err,
            };
        }
        if let DialogKind::GoTo { commits, to } = &self.kind {
            return tabs_shown(&commits[self.pick_index(*to)].line).into_owned();
        }
        self.with_command(|task| {
            let task = match task {
                Some(Ok(task)) => task,
                Some(Err(err)) => return err.clone(),
                None => return String::new(),
            };
            // the paths of a command on many files are cut, for the popup to stay short; wrapping
            // them all took long, each frame; fewer when the files are listed above
            let shown_args = match self.kind {
                DialogKind::Discard { .. } => 6,
                _ => 20,
            };
            let git = |args: &GitArgs| {
                let argv = std::iter::once(args.command.name())
                    .chain(args.args.iter().map(String::as_str));
                let mut shown: Vec<_> = argv
                    .take(shown_args)
                    // paths are taken as they are, which goes without saying
                    .map(|a| a.strip_prefix(":(literal)").unwrap_or(a))
                    .map(|a| shorten_hash(a).into_owned())
                    .collect();
                let count = args.args.len() + 1;
                if count > shown_args {
                    shown.push(format!("… ({} more)", count - shown_args));
                }
                format!("git {}", shown.join(" "))
            };
            // with those run after it
            let command = task.commands.iter().map(git).collect::<Vec<_>>().join("; ");
            if task.stash {
                format!("git stash; {command}; git stash pop")
            } else {
                command
            }
        })
    }
}

impl Field {
    fn text(value: &str, options: Vec<String>, need: Need) -> Field {
        Field::Text {
            input: Input::new(value.to_string()),
            options,
            need,
        }
    }
}

pub fn count_commits(n: usize) -> String {
    if n == 1 {
        "1 commit".into()
    } else {
        format!("{n} commits")
    }
}

// "Delete the branch main", or the heading over a line for each name.
fn names_intro(one: &str, many: &str, names: &[String]) -> Vec<String> {
    match names {
        [name] => vec![format!("{one} {name}")],
        _ => {
            let mut lines = vec![format!("{many}:")];
            lines.extend(
                capped(names.to_vec(), MAX_LISTED)
                    .iter()
                    .map(|n| format!("  {n}")),
            );
            lines
        }
    }
}

// The key typed into a field, `dashes` writing a space as the `-` a branch name takes instead.
fn typed_key(key: KeyEvent, dashes: bool) -> KeyEvent {
    match key.code {
        KeyCode::Char(' ') if dashes => KeyEvent::new(KeyCode::Char('-'), key.modifiers),
        _ => key,
    }
}

// the most items a popup lists, so it fits on the screen
const MAX_LISTED: usize = 10;

// The first `max` items, then a line saying how many more were left out.
fn capped(mut items: Vec<String>, max: usize) -> Vec<String> {
    if items.len() > max {
        let rest = items.len() - max;
        items.truncate(max);
        items.push(format!("… and {rest} more"));
    }
    items
}

// The lines of a rebase's todo list doing `action` to each of `commits`.
fn todo_of(commits: &[DialogCommit], action: &str) -> Vec<String> {
    let todo = commits.iter().map(|c| todo_action(c.hash.as_str(), action));
    todo.collect()
}

// The one name, "main", else how many: "3 branches".
fn names_label(many: &str, names: &[String]) -> String {
    match names {
        [name] => name.clone(),
        _ => format!("{} {many}", names.len()),
    }
}

// Deletes the branches on their remotes, as (remote, branch): one push for those of each remote.
fn delete_on_remotes(branches: &[RemoteBranch]) -> Vec<GitArgs> {
    let mut remotes: Vec<&String> = branches.iter().map(|b| &b.remote).collect();
    remotes.sort();
    remotes.dedup();
    remotes
        .into_iter()
        .map(|remote| {
            // in full, as a tag of the same name makes the short one ambiguous
            let refs: Vec<String> = branches
                .iter()
                .filter(|b| b.remote == *remote)
                .map(|b| format!("refs/heads/{}", b.branch))
                .collect();
            // each where the last fetch left it, else nothing is deleted: commits pushed meanwhile
            // would go unseen
            let mut args: Vec<String> = refs
                .iter()
                .map(|r| format!("--force-with-lease={r}"))
                .collect();
            args.extend([remote.clone(), "--delete".into()]);
            args.extend(refs);
            GitCommand::Push.args(args)
        })
        .collect()
}

// The heading and the commits under it, at most a screenful.
fn commits_intro(heading: &str, commits: &[DialogCommit]) -> Vec<String> {
    let commits = commits.iter().map(|c| c.line.clone()).collect();
    let mut lines = vec![format!("{heading}:")];
    lines.extend(capped(commits, MAX_LISTED).iter().map(|c| format!("  {c}")));
    lines
}

// The commit to make: on which branch, the message beside a bar, and the staged files.
fn commit_preview_lines(preview: &CommitPreview, theme: &ColorTheme) -> Vec<Line<'static>> {
    let dim = Style::default().fg(theme.muted_fg);
    let color = if preview.kind.amends() {
        theme.status_warn_fg
    } else {
        theme.accent_fg
    };
    let bar = || Span::raw("┃ ").fg(color);
    let (action, target) = preview.kind.sentence();
    let mut lines = vec![
        Line::from(vec![
            Span::raw(format!("{action} ")).fg(theme.fg).bold(),
            Span::raw(target).fg(theme.highlight_fg).bold(),
        ]),
        Line::raw(""),
        Line::from(vec![
            bar(),
            Span::raw(tabs_shown(&preview.subject).into_owned())
                .fg(theme.fg)
                .bold(),
        ]),
    ];
    if !preview.body.is_empty() {
        lines.push(Line::from(bar()));
    }
    for line in capped(preview.body.clone(), COMMIT_PREVIEW_LINES) {
        lines.push(Line::from(vec![
            bar(),
            Span::styled(tabs_shown(&line).into_owned(), dim),
        ]));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        match preview.files.len() {
            0 => "No staged changes".to_string(),
            1 => "1 staged file".to_string(),
            n => format!("{n} staged files"),
        },
        dim,
    ));
    let files = preview.files.iter().map(|file| (file, None));
    lines.extend(file_lines(files, MAX_CONTENT_WIDTH, theme));
    lines
}

// The first files with the lines changed in each, where both fit in `width`, and how many more.
fn file_lines<'f>(
    files: impl ExactSizeIterator<Item = (&'f LocalChangeFile, Option<LineCount>)>,
    width: usize,
    theme: &ColorTheme,
) -> Vec<Line<'static>> {
    let more = files.len().saturating_sub(COMMIT_PREVIEW_LINES);
    let line = |(file, count): (&LocalChangeFile, Option<LineCount>)| {
        let mut line = Line::from(vec![
            Span::raw("  "),
            change_span(file.status.symbol(), theme),
            Span::raw(format!(" {}", tabs_shown(&file.path))).fg(theme.fg),
        ]);
        let counts = count_spans(count, theme);
        if line.width() + counts.iter().map(Span::width).sum::<usize>() <= width {
            line.spans.extend(counts);
        }
        line
    };
    let mut lines: Vec<Line> = files.take(COMMIT_PREVIEW_LINES).map(line).collect();
    if more > 0 {
        lines.push(Line::raw(format!("  … and {more} more")).fg(theme.muted_fg));
    }
    lines
}

// A full hash shortened, also before a suffix like "^"; other arguments as they are.
fn shorten_hash(arg: &str) -> std::borrow::Cow<'_, str> {
    let end = arg.find(|c: char| !c.is_ascii_hexdigit());
    let (hash, suffix) = arg.split_at(end.unwrap_or(arg.len()));
    match hash.len() {
        // SHA-1, SHA-256
        40 | 64 => format!("{}{suffix}", &hash[..short_hash_len().min(hash.len())]).into(),
        _ => arg.into(),
    }
}

// The char of `text` drawn at `column`, else the end.
fn char_at(text: &str, column: usize) -> usize {
    let mut width = 0;
    text.chars()
        .take_while(|c| {
            width += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
            width <= column
        })
        .count()
}

pub struct GitDialogWidget<'a> {
    dialog: &'a GitDialog,
    theme: &'a ColorTheme,
    layout: &'a RefCell<PanelLayout>,
    ctx: &'a AppContext,
}

impl<'a> GitDialogWidget<'a> {
    pub fn new(dialog: &'a GitDialog, ctx: &'a AppContext) -> Self {
        GitDialogWidget {
            dialog,
            theme: &ctx.color_theme,
            layout: &ctx.layout,
            ctx,
        }
    }
}

const LABEL_WIDTH: usize = 13;
// the popups are at least this wide, so they don't change width much between fields
const MIN_CONTENT_WIDTH: usize = 50;
// long commit subjects and commands are cut at this width
const MAX_CONTENT_WIDTH: usize = 90;

impl Widget for GitDialogWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let (dialog, theme) = (self.dialog, self.theme);
        let dim = Style::default().fg(theme.muted_fg);
        // the keys are in the status bar

        // the intro, the fields and the summary, a blank line around each one there is
        let mut lines = vec![Line::raw("")];
        if let DialogKind::Commit { preview, .. } = &dialog.kind {
            lines.extend(commit_preview_lines(preview, theme));
            lines.push(Line::raw(""));
        } else if !dialog.intro.is_empty() {
            for (i, line) in dialog.intro.iter().enumerate() {
                // the heading stands out from the commits under it
                lines.push(if i == 0 {
                    Line::raw(tabs_shown(line).into_owned())
                        .fg(theme.accent_fg)
                        .bold()
                } else {
                    Line::raw(tabs_shown(line).into_owned()).fg(theme.fg)
                });
            }
            lines.push(Line::raw(""));
        }
        if let DialogKind::Discard { files, .. } = &dialog.kind {
            if !files.is_empty() {
                // the popup's borders and padding
                let width = MAX_CONTENT_WIDTH.min(area.width.saturating_sub(4).into());
                let files = files.iter().map(|(file, count)| (file, *count));
                lines.extend(file_lines(files, width, theme));
                lines.push(Line::raw(""));
            }
        }
        let mut cursor = None;
        let impossible = dialog.impossible().map(|(field, _)| field);
        let mut checks_started = false;
        // the lines of each files field, its border around them, drawn once the popup is
        let mut files_boxes = vec![];
        // the line of each field, for the clicks
        let mut field_lines = vec![];
        for (i, (label, field)) in dialog.fields.iter().enumerate() {
            if let Field::Files(files) = field {
                if i > 0 {
                    lines.push(Line::raw(""));
                }
                let rows = files.tree.rows().len().clamp(1, FILES_HEIGHT);
                files_boxes.push((i, lines.len(), rows + 2));
                // as wide as popups go, which long paths need, the same as the rows scroll
                let blank = " ".repeat(MAX_CONTENT_WIDTH);
                lines.extend((0..rows + 2).map(|_| Line::raw(blank.clone())));
                continue;
            }
            let selected = i == dialog.selected;
            // the field being changed has a bar beside it, like huh's forms
            let bar = if selected {
                Span::raw("▌ ").fg(theme.highlight_fg)
            } else {
                Span::raw("  ")
            };
            let label_style = if selected {
                Style::default().fg(theme.accent_fg).bold()
            } else {
                Style::default().fg(theme.fg)
            };
            // the bar, the label, then the value between its arrows, and a note after them
            let value_line =
                |[left, right]: [Span<'static>; 2], value: String, note: Span<'static>| {
                    Line::from(vec![
                        bar.clone(),
                        Span::styled(format!("{label:<LABEL_WIDTH$}  "), label_style),
                        left,
                        match impossible == Some(i) {
                            true => Span::raw(value).fg(theme.muted_fg).crossed_out(),
                            false => Span::raw(value).fg(theme.fg).bold(),
                        },
                        right,
                        note,
                    ])
                };
            let line = match field {
                Field::Choice { options, index } => {
                    // the options go around
                    let cycles = selected && (options.len() > 1 || index.is_none());
                    let [left, right] = choice_arrows(cycles, cycles, theme);
                    let more = match index {
                        Some(index) if options.len() > 1 => {
                            format!("  {}/{}", index + 1, options.len())
                        }
                        Some(_) => String::new(),
                        None => format!("  none chosen of {}", options.len()),
                    };
                    let value = index.and_then(|index| options.get(index));
                    let value = value.cloned().unwrap_or_default();
                    value_line([left, right], value, Span::styled(more, dim))
                }
                Field::Text { input, options, .. } => {
                    let value = input.value();
                    let known = options.iter().any(|o| o == value.trim());
                    // a value not among the options, like a new remote branch
                    let note = if value.trim().is_empty() || known || options.is_empty() {
                        ""
                    } else {
                        "  new"
                    };
                    let cycles = selected && !options.is_empty();
                    let [left, right] = choice_arrows(cycles, cycles, theme);
                    let prefix_width = 2 + LABEL_WIDTH + 2;
                    if selected && dialog.editing {
                        let x = prefix_width + 2 + input.visual_cursor();
                        cursor = Some((x as u16, lines.len() as u16));
                    }
                    let note = Span::raw(note).fg(theme.highlight_fg);
                    value_line([left, right], value.to_string(), note)
                }
                // no arrows, there is nothing to choose
                Field::Fixed(value) => value_line(no_choice_arrows(), value.clone(), Span::raw("")),
                Field::Check(checked) => {
                    if !checks_started && i > 0 {
                        lines.push(Line::raw(""));
                    }
                    checks_started = true;
                    Line::from(vec![
                        bar,
                        check_mark(*checked, dim, theme),
                        Span::styled(label.to_string(), label_style),
                    ])
                }
                Field::Files(_) => unreachable!("drawn above"),
            };
            field_lines.push((i, lines.len()));
            lines.push(line);
        }
        if !dialog.fields.is_empty() {
            lines.push(Line::raw(""));
        }
        if let Some((commits, _)) = dialog.push_lines() {
            lines.extend(commits.iter().map(|line| {
                let line = Line::raw(tabs_shown(line).into_owned());
                line.fg(theme.fg)
            }));
            lines.push(Line::raw(""));
        }
        // a line for each, after the conflicts or that they are being looked for
        if dialog.is_checking_conflicts() {
            lines.push(Line::raw("Checking for conflicts…").fg(theme.muted_fg));
        }
        let conflicts = match &dialog.conflicts {
            Conflicts::Found(warning) => Some(warning),
            _ => None,
        };
        let warning = dialog.warning();
        for warning in conflicts
            .into_iter()
            .chain(&dialog.pushed)
            .chain(&warning)
            .flat_map(|w| w.lines())
        {
            lines.push(
                Line::raw(format!("! {warning}"))
                    .fg(theme.status_warn_fg)
                    .bold(),
            );
        }
        // wrapped at spaces, a link or a command can be longer than the popup is wide
        for part in textwrap::wrap(&dialog.summary(), MAX_CONTENT_WIDTH)
            .into_iter()
            .filter(|part| !part.is_empty())
        {
            lines.push(Line::raw(part.into_owned()).patch_style(dim).italic());
        }
        // after the warnings and the summary, when there are any
        if lines.last().is_some_and(|line| line.width() > 0) {
            lines.push(Line::raw(""));
        }

        // where the clicks go: the line of a field, then on it its chevrons and its text, drawn
        // after the bar and the label as `[bar, label, ‹, value, ›, ..]`
        let mut hits = vec![];
        for (i, y) in field_lines {
            hits.push((DialogHit::Field(i), 0, y, usize::MAX));
            let spans = &lines[y].spans;
            let left = spans.iter().take(2).map(Span::width).sum::<usize>();
            let value = left + 2;
            let width = spans.get(3).map_or(0, Span::width);
            match &dialog.fields[i].1 {
                Field::Choice { .. } => {}
                Field::Text { .. } => hits.push((DialogHit::Text(i), value, y, width)),
                Field::Check(_) | Field::Fixed(_) | Field::Files(_) => continue,
            }
            hits.push((DialogHit::Arrow(i, Toward::Previous), left, y, 2));
            hits.push((DialogHit::Arrow(i, Toward::Next), value + width, y, 2));
        }

        let title = focused_title(dialog.title, theme);
        let widths = (MIN_CONTENT_WIDTH, MAX_CONTENT_WIDTH);
        let color = match dialog.loses_work() {
            true => theme.status_error_fg,
            false => theme.accent_fg,
        };
        let (popup, inner) = render_popup(title, color, lines, widths, area, buf, theme);
        for (i, top, height) in files_boxes {
            let Field::Files(files) = &dialog.fields[i].1 else {
                unreachable!("a files field")
            };
            // a panel of its own, like every file tree, lit while it is selected
            let focused = i == dialog.selected;
            let note = format!(
                "{} of {} checked",
                files.checked.len(),
                files.checked.total()
            );
            let label = &dialog.fields[i].0;
            let at = Rect::new(
                inner.x,
                inner.y.saturating_add(top as u16),
                inner.width,
                height as u16,
            )
            .intersection(inner);
            // the filter as it is typed, the caret on it, else as it is
            let typed = files.query.status_input().filter(|_| focused);
            if let Some((text, caret)) = &typed {
                let x = 1 + label.width() + 2 + 1 + text[..*caret].width();
                cursor = Some((x as u16, top as u16));
            }
            let query = typed
                .map(|(text, _)| text)
                .or_else(|| files.query.indicator(files.tree.filter()));
            let title = panel_title(label, [note].into_iter().chain(query), focused, theme);
            let rows = render_panel(buf, at, title, focused, theme);
            // hidden otherwise, like a local changes section's
            let tree_cursor = if focused {
                TreeCursor::Bright
            } else {
                TreeCursor::Hidden
            };
            let offset = render_tree(
                buf,
                rows,
                Target::Dialog(DialogHit::Files(i)),
                &files.tree,
                |file| files.symbols.get(file).copied(),
                |_| false,
                tree_cursor,
                "No files",
                Some(&files.checked),
                None,
                self.ctx,
            );
            // the popup takes no drag, the wheel scrolls it
            render_panel_scrollbar(buf, at, files.tree.rows().len(), offset, focused, theme);
        }
        let mut layout = self.layout.borrow_mut();
        for (hit, x, y, width) in hits {
            let at = Rect::new(
                inner.x.saturating_add(x as u16),
                inner.y.saturating_add(y as u16),
                width.min(u16::MAX as usize) as u16,
                1,
            );
            layout.record(Target::Dialog(hit), at.intersection(inner), RowMap::One);
        }
        // the buttons and the [x], for the mouse only
        let confirm = if dialog.can_run() {
            Style::default().fg(color).bold()
        } else {
            Style::default().fg(theme.muted_fg)
        };
        let buttons = [
            ("[Cancel]", Style::default().fg(theme.fg)),
            ("[Confirm]", confirm),
        ];
        let areas = render_border_buttons(buf, popup, &buttons, theme);
        let close = render_close_button(buf, popup, theme);
        let hits = [DialogHit::Cancel, DialogHit::Confirm]
            .into_iter()
            .zip(areas);
        for (hit, at) in hits.chain(close.map(|at| (DialogHit::Cancel, at))) {
            layout.record(Target::Dialog(hit), at, RowMap::One);
        }
        drop(layout);

        if let Some((x, y)) = cursor {
            let (x, y) = (inner.x + x, inner.y + y);
            if x < inner.right() && y < inner.bottom() {
                buf[(x, y)].set_style(Style::default().reversed());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::git::git;
    use ratatui::crossterm::event::KeyModifiers;
    use rustc_hash::FxHashMap;

    use super::*;

    // What a rebase or merge is doing says it of its first word only: a branch named like it was
    // changed too.
    // A command on many paths shows the first ones only: wrapping all of them, each frame, was
    // slow.
    // The hashes of a SHA-256 repository are 64 characters long.
    #[test]
    fn test_shorten_hash() {
        for len in [40, 64] {
            let hash = "0a".repeat(len / 2);
            assert_eq!(shorten_hash(&hash), "0a0a0a0");
            assert_eq!(shorten_hash(&format!("{hash}^")), "0a0a0a0^");
        }
        for arg in ["0a".repeat(21), "main".into(), "caf\u{e9}".repeat(20)] {
            assert_eq!(shorten_hash(&arg), arg);
        }
    }

    #[test]
    fn test_summary_of_many_paths_is_cut() {
        // all but one, else no paths are needed
        let mut files = files(1000);
        files[0].checked = false;
        let dialog = GitDialog::stash(files, false);
        let summary = dialog.summary();
        assert!(summary.contains("more)"), "{summary}");
        assert!(summary.len() < 400, "{summary}");
    }

    #[test]
    fn test_running_rebase_and_merge_keep_the_names() {
        let running = |dialog: GitDialog| dialog.command().unwrap().unwrap().running;
        assert_eq!(
            running(GitDialog::rebase(
                "Rebased",
                "x".into(),
                "Rebased-2",
                false,
                Between::default()
            )),
            "Rebasing Rebased onto Rebased-2"
        );
        assert_eq!(
            running(GitDialog::merge(
                "Merged",
                "x".into(),
                "Merged-2",
                MergeConfig::default(),
                true
            )),
            "Merging Merged-2 into Merged"
        );
    }

    #[test]
    fn test_typing_popups_open_typing_into_text() {
        let hash = CommitHash::from("0123456789abcdef0123456789abcdef01234567");
        let dialogs = [
            GitDialog::stash(files(1), false),
            GitDialog::create_branch_from(
                NamedRef::Branch("main".into()),
                vec![],
                &[],
                Tracks::SameName,
            ),
            GitDialog::edit_branch("main", None, vec![]),
            GitDialog::edit_remote("origin", "url"),
            GitDialog::add_remote(),
            GitDialog::create_tag(StartPoint::Commit(hash), Need::Optional),
        ];
        for dialog in dialogs {
            assert!(dialog.is_editing() && dialog.can_edit(), "{}", dialog.title);
        }
    }

    #[test]
    fn test_popups_look_alike() {
        use crate::{
            test_support::ui::{
                assert_fills_bg, assert_popup_frame, popup_rect, test_ctx_with, theme_with_bg,
            },
            widget::style::mark_selected_bar,
        };

        let theme = theme_with_bg();
        let ctx = test_ctx_with(theme.clone());
        // the bar beside the selected row of a list, which the selected field matches
        let mut list_bar = Buffer::empty(Rect::new(0, 0, 1, 1));
        mark_selected_bar(&mut list_bar, 0, 0, true, &theme);

        let preview = CommitPreview {
            base: None,
            kind: CommitKind::New {
                branch: Some("main".into()),
                finishing: None,
            },
            subject: "subject".into(),
            body: vec!["body".into()],
            files: vec![LocalChangeFile {
                path: "a.rs".into(),
                orig_path: None,
                status: crate::git::LocalChangeStatus::Modified,
            }],
        };
        let dialogs = [
            GitDialog::abort(Operation::Rebase),
            GitDialog::stash(files(15), false),
            GitDialog::merge(
                "main",
                "feature".into(),
                "feature",
                MergeConfig::default(),
                true,
            ),
            GitDialog::delete_branches(
                vec![
                    ("a".into(), commit('a').hash),
                    ("b".into(), commit('b').hash),
                ],
                Unmerged {
                    locally: vec!["a".into()],
                    ..Default::default()
                },
                vec![],
            ),
            GitDialog::commit(preview, GitTask::default()),
            GitDialog::remote(RemoteAction::Push, info()).unwrap(),
            GitDialog::create_tag(
                StartPoint::Ref(NamedRef::Branch("main".into())),
                Need::Optional,
            ),
            GitDialog::open_link(
                vec![PageLink {
                    remote: "origin".into(),
                    page: "Commit".into(),
                    url: "https://h/c".into(),
                }],
                LinkAction::Open,
            ),
        ];
        for dialog in &dialogs {
            let area = Rect::new(0, 0, 100, 30);
            let mut buf = Buffer::empty(area);
            GitDialogWidget::new(dialog, &ctx).render(area, &mut buf);
            let rect = popup_rect(&buf);
            let color = match dialog.loses_work() {
                true => theme.status_error_fg,
                false => theme.accent_fg,
            };
            assert_popup_frame(&buf, rect, color);
            assert_fills_bg(&buf, rect, &theme, &[]);
            // one blank line between the parts, and around them
            let inner = rect.inner(ratatui::layout::Margin::new(1, 1));
            let blank = |y| (inner.left()..inner.right()).all(|x| buf[(x, y)].symbol() == " ");
            assert!(
                blank(inner.top()) && blank(inner.bottom() - 1),
                "{}",
                dialog.title
            );
            for y in inner.top()..inner.bottom() - 1 {
                assert!(!(blank(y) && blank(y + 1)), "{}", dialog.title);
            }
            for y in rect.top()..rect.bottom() {
                for x in rect.left()..rect.right() {
                    if buf[(x, y)].symbol() == "▌" {
                        assert_eq!(buf[(x, y)].fg, list_bar[(0, 0)].fg, "{}", dialog.title);
                    }
                }
            }
        }
    }

    fn info() -> RemoteInfo {
        let mut remote_branches = FxHashMap::default();
        remote_branches.insert("origin".into(), vec!["main".into(), "dev".into()]);
        remote_branches.insert("fork".into(), vec!["topic".into()]);
        let mut upstreams = FxHashMap::default();
        let origin_main = RemoteBranch {
            remote: "origin".into(),
            branch: "main".into(),
        };
        upstreams.insert("main".into(), origin_main);
        RemoteInfo {
            current_branch: Some("main".into()),
            pruned: vec![],
            remotes: vec!["fork".into(), "origin".into()],
            remote_branches,
            branches: vec!["main".into(), "topic".into()],
            upstreams,
            pull_type: PullType::Rebase,
            rebase_auto_stash: false,
            merge_auto_stash: false,
            ..Default::default()
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    // The git command the popup runs.
    fn run(outcome: DialogOutcome) -> GitTask {
        match outcome {
            DialogOutcome::Send(event) => match *event {
                AppEvent::StartTask(task) => task,
                event => panic!("no git command but {event:?}"),
            },
            outcome => panic!("nothing runs but {outcome:?}"),
        }
    }

    // The link the popup opens or copies.
    fn opened(outcome: DialogOutcome) -> (String, LinkAction) {
        match outcome {
            DialogOutcome::Send(event) => match *event {
                AppEvent::OpenUrl { url, action } => (url, action),
                event => panic!("no link but {event:?}"),
            },
            outcome => panic!("nothing opens but {outcome:?}"),
        }
    }

    fn press(dialog: &mut GitDialog, event: UserEvent) -> DialogOutcome {
        dialog.handle_key(Some(event), key(KeyCode::Null))
    }

    fn args(dialog: &GitDialog) -> String {
        let task = dialog.command().unwrap().unwrap();
        task.commands[0].to_string()
    }

    fn commit(n: char) -> DialogCommit {
        DialogCommit {
            hash: n.to_string().repeat(40).as_str().into(),
            line: format!("{n} subject"),
        }
    }

    #[test]
    fn test_reset_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "t"]);
        git(path, &["config", "user.email", "t@t"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        let write = |name: &str, text: &str| std::fs::write(path.join(name), text).unwrap();
        write("a", "1\n");
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "root"]);
        write("a", "2\n");
        write("n", "x\n");
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "c1"]);
        git(path, &["mv", "n", "m"]);
        git(path, &["commit", "-q", "-m", "c2"]);
        git(path, &["rm", "-q", "a"]);
        git(path, &["commit", "-q", "-m", "c3"]);
        write("m", "y\n");
        git(path, &["commit", "-q", "-am", "c4"]);

        // the files there are, with their content, after resetting `change` of the commit `back`
        // from HEAD, at it or before it
        let reset = |back: usize, change: FileChange, before: bool| -> String {
            let hash = git(path, &["rev-parse", &format!("HEAD~{back}")]);
            let commit = DialogCommit {
                hash: hash.trim().into(),
                line: String::new(),
            };
            let mut dialog = GitDialog::reset_files(commit, vec![change]);
            if before {
                press(&mut dialog, UserEvent::NavigateRight);
            }
            crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();
            let status = git(path, &["status", "--porcelain"]);
            git(path, &["reset", "-q", "--hard"]);
            status
        };
        let path_of = |p: &str| p.to_string();
        use FileChange::*;
        assert_eq!(reset(3, Modify { path: path_of("a") }, true), "A  a\n");
        // added by c1, before it: already gone
        assert_eq!(reset(3, Add { path: path_of("n") }, true), "");
        let renamed = || Move {
            from: path_of("n"),
            to: path_of("m"),
        };
        assert_eq!(reset(2, renamed(), false), "M  m\n");
        assert_eq!(reset(2, renamed(), true), "D  m\nA  n\n");
        // deleted by c3, at it: already gone; before it, back
        assert_eq!(reset(1, Delete { path: path_of("a") }, false), "");
        assert_eq!(reset(1, Delete { path: path_of("a") }, true), "A  a\n");
        // the root has no parent: what it added goes
        assert_eq!(reset(4, Add { path: path_of("m") }, true), "D  m\n");
        // a path is no glob: resetting `[b]` leaves the edit of `b` it would match
        write("b", "1\n");
        write("[b]", "1\n");
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "c5"]);
        write("b", "2\n");
        assert_eq!(
            reset(
                0,
                Modify {
                    path: path_of("[b]")
                },
                true
            ),
            "D  [b]\n M b\n"
        );
    }

    #[test]
    fn test_reset_several_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "t"]);
        git(path, &["config", "user.email", "t@t"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        for name in ["a", "b"] {
            std::fs::write(path.join(name), "1\n").unwrap();
        }
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "root"]);
        for name in ["a", "b"] {
            std::fs::write(path.join(name), "2\n").unwrap();
        }
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "c1"]);
        for name in ["a", "b"] {
            std::fs::write(path.join(name), "dirty\n").unwrap();
        }

        let hash = git(path, &["rev-parse", "HEAD"]);
        let commit = DialogCommit {
            hash: hash.trim().into(),
            line: String::new(),
        };
        let changes = ["a", "b"]
            .map(|path| FileChange::Modify {
                path: path.to_string(),
            })
            .to_vec();
        let dialog = GitDialog::reset_files(commit, changes);
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();
        for name in ["a", "b"] {
            assert_eq!(std::fs::read_to_string(path.join(name)).unwrap(), "2\n");
        }
    }

    #[test]
    fn test_reset_many_files_caps_the_listed_paths() {
        let commit = DialogCommit {
            hash: "a".repeat(40).as_str().into(),
            line: "commit".into(),
        };
        let changes: Vec<FileChange> = (0..20)
            .map(|i| FileChange::Modify {
                path: format!("f{i:02}"),
            })
            .collect();
        let dialog = GitDialog::reset_files(commit, changes);
        let intro = dialog.intro();
        assert_eq!(intro[0], "Reset 20 files to");
        assert!(intro.iter().any(|line| line.contains("… and 10 more")));
        assert!(intro.len() <= 2 + MAX_LISTED + 1, "{intro:?}");
    }

    // Many files reset in one restore and one rm, in parts as long as a command line takes: one
    // git command ran per file, every one listed in the popup, drawn each frame.
    #[test]
    fn test_reset_many_files_in_few_commands() {
        let commit = DialogCommit {
            hash: "a".repeat(40).as_str().into(),
            line: "commit".into(),
        };
        let changes: Vec<FileChange> = (0..20_000)
            .map(|i| match i % 2 {
                0 => FileChange::Modify {
                    path: format!("f{i:05}"),
                },
                _ => FileChange::Delete {
                    path: format!("f{i:05}"),
                },
            })
            .collect();
        let dialog = GitDialog::reset_files(commit, changes);
        let task = dialog.command().unwrap().unwrap();
        assert!(task.commands.len() <= 4, "{} commands", task.commands.len());
    }

    // Files to stash, named f00 and on, every one checked.
    fn files(n: usize) -> Vec<StashFile> {
        (0..n)
            .map(|i| file(&format!("f{i:02}"), true, false))
            .collect()
    }

    fn file(path: &str, checked: bool, staged_removal: bool) -> StashFile {
        StashFile {
            path: path.into(),
            symbol: "M",
            checked,
            staged_removal,
        }
    }

    // The files of the stash popup, its second field.
    fn files_of(dialog: &mut GitDialog) -> &mut FilesField {
        match &mut dialog.fields[1].1 {
            Field::Files(files) => files,
            field => panic!("no files but {field:?}"),
        }
    }

    #[test]
    fn test_stash_checked_files() {
        // rows: a file each
        let files = vec![
            file("a", true, false),
            // the new name of a staged rename
            file("b", false, true),
            file("c", true, false),
            file("d", false, false),
        ];
        let mut dialog = GitDialog::stash(files, false);
        // it opens typing the message
        dialog.editing = false;
        dialog.selected = 1;
        let toggle = |dialog: &mut GitDialog, row: usize| {
            files_of(dialog).tree.select_index(row);
            press(dialog, UserEvent::Select);
        };
        let done = |dialog: &GitDialog| dialog.command().unwrap().unwrap().done;
        let err = |dialog: &GitDialog| dialog.command().unwrap().unwrap_err();

        assert!(
            args(&dialog).ends_with("-- :(literal)a :(literal)c"),
            "{}",
            args(&dialog)
        );
        assert_eq!(done(&dialog), "Stashed 2 files");
        // a staged rename or deletion git can't stash by its path, said in the popup
        toggle(&mut dialog, 1);
        assert!(
            err(&dialog).starts_with("b is staged as deleted or renamed"),
            "{}",
            err(&dialog)
        );
        assert!(!dialog.can_run());
        assert_eq!(dialog.summary(), err(&dialog));
        assert_eq!(dialog.warning(), None);
        // all of them stash with no paths, which git takes, new changes too, as the popup says
        toggle(&mut dialog, 3);
        assert!(!args(&dialog).contains(" -- "), "{}", args(&dialog));
        assert_eq!(done(&dialog), "Stashed all changes");
        assert!(dialog
            .warning()
            .is_some_and(|w| w.contains("since this opened")));
        // nothing checked
        for row in 0..4 {
            toggle(&mut dialog, row);
        }
        assert_eq!(err(&dialog), "No files checked");
    }

    // More checked files than a command line takes are refused, nothing run: git would fail after
    // saving the stash.
    #[test]
    fn test_stash_refuses_more_paths_than_a_command_line_takes() {
        let mut files: Vec<StashFile> = (0..60_000)
            .map(|i| {
                file(
                    &format!("a/directory/with/a/longer/name/f{i:05}"),
                    true,
                    false,
                )
            })
            .collect();
        files[0].checked = false;
        let dialog = GitDialog::stash(files, false);
        let err = dialog.command().unwrap().unwrap_err();
        assert!(err.contains("more than git can stash by name"), "{err}");
        assert!(!dialog.can_run());
    }

    // An untracked repository inside, which git lists as `nested/`, is checked and unchecked by
    // its row `nested`.
    #[test]
    fn test_stash_nested_repository() {
        let mut dialog = GitDialog::stash(
            vec![file("a", true, false), file("nested/", true, false)],
            false,
        );
        dialog.editing = false;
        dialog.selected = 1;
        assert_eq!(&*files_of(&mut dialog).tree.rows()[1].path, "nested");
        files_of(&mut dialog).tree.select_index(1);
        let files = files_of(&mut dialog);
        assert!(files.checked.row_checked(&files.tree.rows()[1]));
        press(&mut dialog, UserEvent::Select);
        assert!(
            args(&dialog).ends_with("-- :(literal)a"),
            "{}",
            args(&dialog)
        );
    }

    // `/` filters the files as in every file tree; a folder checks only those shown, and esc
    // clears the filter before it cancels.
    #[test]
    fn test_stash_files_filter() {
        let ctx = crate::test_support::ui::test_ctx();
        let paths = ["dir/a", "dir/b", "f00", "fa"];
        let mut dialog =
            GitDialog::stash(paths.iter().map(|p| file(p, true, false)).collect(), false);
        dialog.editing = false;
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Search);
        assert!(dialog.is_editing());
        assert_eq!(
            dialog.keys(SearchOptions::default()),
            typing_keys(SearchOptions::default(), SearchKind::Names)
        );
        for c in "a".chars() {
            assert!(dialog.type_filter(&ctx, key(KeyCode::Char(c))));
        }
        assert!(dialog.type_filter(&ctx, key(KeyCode::Enter)));
        assert!(!dialog.is_editing());
        let shown: Vec<String> = files_of(&mut dialog)
            .tree
            .rows()
            .iter()
            .map(|r| r.path.to_string())
            .collect();
        assert_eq!(shown, ["dir/a", "fa"]);
        // in their folders, the folder unchecks the files shown only
        press(&mut dialog, UserEvent::ToggleTreeView);
        assert_eq!(&*files_of(&mut dialog).tree.rows()[0].path, "dir");
        files_of(&mut dialog).tree.select_index(0);
        press(&mut dialog, UserEvent::Select);
        assert!(
            args(&dialog).ends_with("-- :(literal)dir/b :(literal)f00 :(literal)fa"),
            "{}",
            args(&dialog)
        );
        // esc clears the filter, the files checked as they were, then cancels
        assert!(matches!(
            press(&mut dialog, UserEvent::Cancel),
            DialogOutcome::None
        ));
        assert_eq!(files_of(&mut dialog).tree.rows().len(), 5);
        assert!(args(&dialog).ends_with("-- :(literal)dir/b :(literal)f00 :(literal)fa"));
        assert!(matches!(
            press(&mut dialog, UserEvent::Cancel),
            DialogOutcome::Close
        ));
    }

    #[test]
    fn test_stash_files_scroll() {
        use crate::test_support::ui::{popup_rect, row_text, test_ctx};
        let ctx = test_ctx();
        let draw = |dialog: &GitDialog| {
            let area = Rect::new(0, 0, 100, 30);
            let mut buf = Buffer::empty(area);
            GitDialogWidget::new(dialog, &ctx).render(area, &mut buf);
            let text = (0..area.height)
                .map(|y| row_text(&buf, y))
                .collect::<Vec<_>>()
                .join("\n");
            (text, popup_rect(&buf))
        };
        let mut dialog = GitDialog::stash(files(15), false);
        // the first files, in a border of their own
        let (shown, popup) = draw(&dialog);
        assert!(shown.contains("Files  15 of 15 checked"), "{shown}");
        let row = shown.lines().find(|line| line.contains("f00")).unwrap();
        assert!(row.contains("[•] M f00"), "{row}");
        // the scrollbar on its right border
        assert!(
            shown.lines().any(|line| line.trim_end().ends_with("█ │")),
            "{shown}"
        );
        assert!(shown.contains("f09") && !shown.contains("f10"), "{shown}");

        // up from the message goes around to the last file, scrolled to
        dialog.editing = false;
        press(&mut dialog, UserEvent::NavigateUp);
        let (shown, _) = draw(&dialog);
        assert!(shown.contains("f14") && !shown.contains("f04"), "{shown}");

        // the wheel scrolls it, up to its ends, the selection staying, the popup as high
        dialog.wheel(1, -3);
        let (shown, scrolled) = draw(&dialog);
        assert!(shown.contains("f02") && !shown.contains("f01"), "{shown}");
        assert_eq!(scrolled, popup);
        dialog.wheel(1, -10);
        assert!(draw(&dialog).0.contains("f00"));
        dialog.wheel(1, 100);
        assert!(!draw(&dialog).0.contains("f04"));
        assert_eq!(
            (dialog.selected, files_of(&mut dialog).tree.cursor()),
            (1, 14)
        );

        // the files scroll once the selection goes past their top
        for _ in 0..10 {
            press(&mut dialog, UserEvent::NavigateUp);
        }
        let (shown, _) = draw(&dialog);
        assert!(shown.contains("f04") && !shown.contains("f14"), "{shown}");
    }

    #[test]
    fn test_stash_files_move_as_every_file_tree() {
        use UserEvent::*;
        let mut dialog = GitDialog::stash(files(15), false);
        dialog.editing = false;
        // as drawn
        files_of(&mut dialog).tree.scroll(FILES_HEIGHT, 0);
        let cursor = |dialog: &mut GitDialog| files_of(dialog).tree.cursor();
        // the keys of the files work in them only
        assert!(!dialog.keys(SearchOptions::default()).takes(HalfPageDown));
        press(&mut dialog, NavigateDown);
        assert_eq!((dialog.selected, cursor(&mut dialog)), (1, 0));
        assert!(
            dialog.keys(SearchOptions::default()).takes(HalfPageDown)
                && dialog.keys(SearchOptions::default()).takes(ToggleTreeView)
        );
        // half of the 10 rows shown
        press(&mut dialog, HalfPageDown);
        assert_eq!(cursor(&mut dialog), 5);
        press(&mut dialog, GoToBottom);
        assert_eq!(cursor(&mut dialog), 14);
        press(&mut dialog, GoToTop);
        assert_eq!(cursor(&mut dialog), 0);
        // ctrl-e scrolls, the selection staying in view
        press(&mut dialog, ScrollDown);
        assert_eq!(cursor(&mut dialog), 1);
        // a list by default, a tree with the key
        assert_eq!(files_of(&mut dialog).tree.view(), TreeView::List);
        press(&mut dialog, ToggleTreeView);
        assert_eq!(files_of(&mut dialog).tree.view(), TreeView::Tree);
        // up from the first row goes on to the message
        press(&mut dialog, GoToTop);
        press(&mut dialog, NavigateUp);
        assert_eq!(dialog.selected, 0);
        assert!(!dialog.keys(SearchOptions::default()).takes(GoToTop));
        // and around into the files from their last row, down from it back to the message
        press(&mut dialog, NavigateUp);
        assert_eq!((dialog.selected, cursor(&mut dialog)), (1, 14));
        press(&mut dialog, NavigateDown);
        assert_eq!(dialog.selected, 0);
    }

    #[test]
    fn test_fixed_values_have_no_arrows() {
        use crate::test_support::ui::{find_row, row_text, test_ctx};
        let ctx = test_ctx();
        let draw = |dialog: &GitDialog| {
            let area = Rect::new(0, 0, 100, 20);
            let mut buf = Buffer::empty(area);
            GitDialogWidget::new(dialog, &ctx).render(area, &mut buf);
            buf
        };
        // from a commit of the graph, or a tag where the cursor is: nothing else to choose
        let commit = || "a".repeat(40).as_str().into();
        for (dialog, label) in [
            (GitDialog::create_branch_at(commit()), "From"),
            (
                GitDialog::create_tag(StartPoint::Commit(commit()), Need::Optional),
                "At",
            ),
        ] {
            let buf = draw(&dialog);
            let row = row_text(&buf, find_row(&buf, label));
            assert!(!row.contains('‹') && !row.contains('›'), "{row}");
            assert!(row.contains("aaaaaaa"), "{row}");
        }
        // from a branch of the sidebar the start can be chosen, even when it's the only branch
        let main = || NamedRef::Branch("main".into());
        let buf = draw(&GitDialog::create_branch_from(
            main(),
            vec!["dev".into()],
            &[],
            Tracks::SameName,
        ));
        assert!(row_text(&buf, find_row(&buf, "From")).contains("‹ main ›"));
        let buf = draw(&GitDialog::create_branch_from(
            main(),
            vec!["main".into()],
            &[],
            Tracks::SameName,
        ));
        assert!(row_text(&buf, find_row(&buf, "From")).contains("‹ main ›"));
    }

    #[test]
    fn test_enter_goes_to_empty_required_fields() {
        let mut dialog = GitDialog::create_tag(
            StartPoint::Ref(NamedRef::Branch("main".into())),
            Need::Optional,
        );
        let enter = key(KeyCode::Enter);
        // the name, still empty, stays typed into
        dialog.handle_key(Some(UserEvent::Confirm), enter);
        assert_eq!((dialog.selected, dialog.editing), (0, true));
        dialog.handle_key(None, key(KeyCode::Char('v')));
        // the message is optional, so typing is done
        dialog.handle_key(Some(UserEvent::Confirm), enter);
        assert_eq!((dialog.selected, dialog.editing), (0, false));
        assert_eq!(args(&dialog), "tag v refs/heads/main");

        // enter on the popup goes to the empty URL instead of failing
        let mut dialog = GitDialog::add_remote();
        dialog.handle_key(None, key(KeyCode::Char('o')));
        dialog.handle_key(Some(UserEvent::Confirm), key(KeyCode::Esc));
        assert!(matches!(
            press(&mut dialog, UserEvent::Confirm),
            DialogOutcome::None
        ));
        assert_eq!((dialog.selected, dialog.editing), (1, true));
    }

    #[test]
    fn test_remote_name_or_url_starting_with_a_dash() {
        // git would read it as an option, printing its usage
        let refused = |name: &str, url: &str| {
            let mut dialog = GitDialog::add_remote();
            for (field, text) in [name, url].into_iter().enumerate() {
                dialog.selected = field;
                dialog.editing = true;
                text.chars()
                    .for_each(|c| _ = dialog.handle_key(None, key(KeyCode::Char(c))));
            }
            dialog.editing = false;
            dialog.command().unwrap().unwrap_err()
        };
        assert!(refused("-f", "https://x/y.git").contains("can't start with -"));
        assert!(refused("up", "--mirror=fetch").contains("can't start with -"));
    }

    #[test]
    fn test_no_pull_while_detached() {
        let detached = RemoteInfo {
            current_branch: None,
            ..info()
        };
        assert!(GitDialog::remote(RemoteAction::Pull, detached.clone()).is_err());
        assert!(GitDialog::remote(RemoteAction::Fetch, detached).is_ok());
        // nothing fetched, nothing to choose to pull
        let unfetched = RemoteInfo {
            remote_branches: FxHashMap::default(),
            ..info()
        };
        let refused = GitDialog::remote(RemoteAction::Pull, unfetched).unwrap_err();
        assert_eq!(refused, "No remote has a branch to pull, fetch first");
    }

    #[test]
    fn test_delete_tags_names_the_remote() {
        let dialog = GitDialog::delete_tags(vec!["v1".into()], Some("fork".into()));
        assert_eq!(dialog.fields[0].0, "Delete them from fork too");
        let dialog = GitDialog::delete_tags(vec!["v1".into()], None);
        assert!(dialog.fields.is_empty());

        // on the remote first: failing there, offline say, nothing is deleted yet to retry it
        let commands = |dialog: &GitDialog| -> Vec<String> {
            let task = dialog.command().unwrap().unwrap();
            task.commands.iter().map(ToString::to_string).collect()
        };
        let mut dialog = GitDialog::delete_tags(vec!["v1".into()], Some("fork".into()));
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            commands(&dialog),
            ["push fork --delete refs/tags/v1", "tag -d v1"]
        );
        let upstreams = vec![RemoteBranch {
            remote: "origin".into(),
            branch: "a".into(),
        }];
        let mut dialog = GitDialog::delete_branches(
            vec![("a".into(), commit('a').hash)],
            Unmerged::default(),
            upstreams,
        );
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            commands(&dialog),
            [
                "push --force-with-lease=refs/heads/a origin --delete refs/heads/a",
                "branch -D a"
            ]
        );
    }

    #[test]
    fn test_a_space_typed_in_a_branch_name_is_a_dash() {
        let typed = |dialog: &mut GitDialog, text: &str| {
            for c in text.chars() {
                dialog.handle_key(None, key(KeyCode::Char(c)));
            }
        };

        // a new branch: the name git takes, as it is typed
        let mut dialog = GitDialog::create_branch_from(
            NamedRef::Branch("main".into()),
            vec![],
            &[],
            Tracks::SameName,
        );
        typed(&mut dialog, "my new branch");
        assert_eq!(args(&dialog), "checkout -b my-new-branch refs/heads/main");

        // a rename
        let mut dialog = GitDialog::edit_branch("topic", None, vec![]);
        dialog.handle_key(None, key(KeyCode::End));
        typed(&mut dialog, " and more");
        assert_eq!(args(&dialog), "branch -m topic topic-and-more");

        // the branch named on the remote by a push
        let info = RemoteInfo {
            current_branch: Some("topic".into()),
            remotes: vec!["origin".into()],
            branches: vec!["topic".into()],
            ..Default::default()
        };
        let mut dialog = GitDialog::remote(RemoteAction::Push, info).unwrap();
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::DialogEdit);
        for _ in 0.."topic".len() {
            dialog.handle_key(None, key(KeyCode::Backspace));
        }
        typed(&mut dialog, "my branch");
        assert_eq!(
            args(&dialog),
            "push --set-upstream origin refs/heads/topic:refs/heads/my-branch"
        );

        // other text keeps its spaces, like the message of a tag
        let mut dialog = GitDialog::create_tag(
            StartPoint::Commit("a".repeat(40).as_str().into()),
            Need::Optional,
        );
        typed(&mut dialog, "v1");
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::DialogEdit);
        typed(&mut dialog, "a message");
        let task = dialog.command().unwrap().unwrap();
        assert!(task.commands[0].to_string().contains("a message"));
    }

    #[test]
    fn test_bad_names_and_upstreams_are_refused() {
        // `git branch -D feature` would delete feature
        let mut dialog = GitDialog::create_branch_from(
            NamedRef::Branch("feature".into()),
            vec![],
            &[],
            Tracks::SameName,
        );
        dialog.handle_key(None, key(KeyCode::Char('-')));
        dialog.handle_key(None, key(KeyCode::Char('D')));
        assert!(dialog.command().unwrap().is_err());
        // `git branch -m topic -f` would overwrite topic with the current branch
        let mut dialog = GitDialog::edit_branch("topic", None, vec![]);
        dialog.handle_key(None, key(KeyCode::End));
        for _ in 0..5 {
            dialog.handle_key(None, key(KeyCode::Backspace));
        }
        dialog.handle_key(None, key(KeyCode::Char('-')));
        dialog.handle_key(None, key(KeyCode::Char('f')));
        assert!(dialog.command().unwrap().is_err());
        // the upstream only chosen among the remote branches, or none
        let remote_branches = vec!["origin/main".to_string()];
        let mut dialog = GitDialog::edit_branch("topic", None, remote_branches);
        dialog.handle_key(None, key(KeyCode::Esc));
        press(&mut dialog, UserEvent::NavigateDown);
        assert!(!dialog.can_edit());
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(
            args(&dialog),
            "branch --set-upstream-to=refs/remotes/origin/main topic"
        );
        // renamed, an upstream gone from the remote stays, not unset
        let remote_branches = vec!["origin/main".to_string()];
        let gone = Some("origin/gone".to_string());
        let mut dialog = GitDialog::edit_branch("topic", gone, remote_branches);
        dialog.handle_key(None, key(KeyCode::Char('2')));
        let task = dialog.command().unwrap().unwrap();
        assert_eq!(
            task.commands,
            [GitCommand::Branch.args(["-m", "topic", "topic2"])]
        );
        // from a commit, or a tag at it, where the cursor is
        let dialog = GitDialog::create_branch_at("a".repeat(40).as_str().into());
        assert!(matches!(&dialog.fields[1].1, Field::Fixed(_)));
        let dialog = GitDialog::create_tag(
            StartPoint::Commit("a".repeat(40).as_str().into()),
            Need::Optional,
        );
        assert!(matches!(&dialog.fields[2].1, Field::Fixed(_)));
        let mut dialog =
            GitDialog::create_tag(StartPoint::Ref(NamedRef::Tag("v1".into())), Need::Optional);
        dialog.handle_key(None, key(KeyCode::Char('-')));
        dialog.handle_key(None, key(KeyCode::Char('d')));
        assert!(dialog.command().unwrap().is_err());
        dialog.handle_key(None, key(KeyCode::Home));
        dialog.handle_key(None, key(KeyCode::Delete));
        assert_eq!(args(&dialog), "tag d refs/tags/v1");
    }

    // From the sidebar: the remote fetched, the branch pushed with its remote following.
    #[test]
    fn test_set_to_the_remote_or_branch_of_the_sidebar() {
        let fork = RemoteFrom::Remote("fork".into());
        let dialog = GitDialog::remote(RemoteAction::Fetch, info())
            .unwrap()
            .set_to(&fork);
        assert_eq!(args(&dialog), "fetch fork");
        let topic = RemoteFrom::Branch("topic".into());
        let dialog = GitDialog::remote(RemoteAction::Push, info())
            .unwrap()
            .set_to(&topic);
        assert!(args(&dialog).contains("topic"), "{}", args(&dialog));
        // a branch to a fetch, a remote to a push: left as they were
        let dialog = GitDialog::remote(RemoteAction::Fetch, info())
            .unwrap()
            .set_to(&topic);
        assert_eq!(args(&dialog), "fetch origin");
    }

    #[test]
    fn test_fetch_defaults_to_upstream_remote() {
        let mut dialog = GitDialog::remote(RemoteAction::Fetch, info()).unwrap();
        assert_eq!(args(&dialog), "fetch origin");
        assert!(dialog.command().unwrap().unwrap().is_remote());
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(args(&dialog), "fetch fork");
        assert!(matches!(
            press(&mut dialog, UserEvent::Cancel),
            DialogOutcome::Close
        ));
    }

    #[test]
    fn test_no_remotes() {
        let info = RemoteInfo {
            remotes: vec![],
            ..info()
        };
        assert!(GitDialog::remote(RemoteAction::Pull, info).is_err());
    }

    #[test]
    fn test_pull_auto_stash_follows_config() {
        let info = RemoteInfo {
            rebase_auto_stash: true,
            ..info()
        };
        let mut dialog = GitDialog::remote(RemoteAction::Pull, info).unwrap();
        assert_eq!(
            args(&dialog),
            "pull --rebase --autostash origin refs/heads/main"
        );

        // merging follows merge.autoStash, which is not set
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateLeft);
        assert_eq!(
            args(&dialog),
            "pull --no-rebase --ff-only --no-autostash origin refs/heads/main"
        );

        // once changed, the choice stays
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        press(&mut dialog, UserEvent::NavigateUp);
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(
            args(&dialog),
            "pull --rebase --autostash origin refs/heads/main"
        );
        press(&mut dialog, UserEvent::NavigateLeft);
        assert_eq!(
            args(&dialog),
            "pull --no-rebase --ff-only --autostash origin refs/heads/main"
        );
    }

    #[test]
    fn test_merge_type_follows_config() {
        let merge = |config| GitDialog::merge("main", "feature".into(), "feature", config, true);
        let of = |fast_forward| MergeConfig {
            fast_forward,
            ..Default::default()
        };
        let dialog = merge(of(FastForward::Never));
        assert_eq!(args(&dialog), "merge --no-ff --no-edit feature");
        let dialog = merge(of(FastForward::Only));
        assert_eq!(args(&dialog), "merge --ff-only feature");
        // what mergeOptions say is taken back by choosing otherwise
        let mut dialog = merge(MergeConfig {
            squash: true,
            ..Default::default()
        });
        assert_eq!(args(&dialog), "merge --ff --squash feature");
        dialog.change(Toward::Next);
        assert_eq!(
            args(&dialog),
            "merge --no-ff --no-commit --no-squash feature"
        );
        let mut dialog = merge(MergeConfig {
            no_commit: true,
            ..Default::default()
        });
        assert_eq!(args(&dialog), "merge --no-ff --no-commit feature");
        dialog.change(Toward::Next);
        assert_eq!(args(&dialog), "merge --ff --no-edit --commit feature");
        let dialog = GitDialog::rebase(
            "main",
            "feature".into(),
            "feature",
            false,
            Between::default(),
        );
        assert_eq!(args(&dialog), "rebase --no-autostash feature");
    }

    #[test]
    fn test_open_link() {
        let link = |remote: &str, page: &str, url: &str| PageLink {
            remote: remote.into(),
            page: page.into(),
            url: url.into(),
        };
        let links = vec![
            link("origin", "Branch", "https://h/o/r/tree/b"),
            link("origin", "Pull request", "https://h/o/r/compare/b"),
        ];
        // the branch first, the pull request chosen with the toggle; o again opens it
        let mut dialog = GitDialog::open_link(links, LinkAction::Open);
        assert_eq!(dialog.fields.len(), 1);
        assert_eq!(dialog.summary(), "https://h/o/r/tree/b");
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            opened(press(&mut dialog, UserEvent::OpenInBrowser)),
            ("https://h/o/r/compare/b".into(), LinkAction::Open)
        );
        // the remote chosen first, then the page on it
        let links = vec![
            link("origin", "Branch", "https://h/o/r/tree/b"),
            link("origin", "Pull request", "https://h/o/r/compare/b"),
            link("up", "Branch", "https://h/u/r/tree/b"),
            link("up", "Pull request", "https://h/u/r/compare/b"),
        ];
        let mut dialog = GitDialog::open_link(links, LinkAction::Copy);
        press(&mut dialog, UserEvent::Select);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            opened(press(&mut dialog, UserEvent::Confirm)),
            ("https://h/u/r/compare/b".into(), LinkAction::Copy)
        );
        // a remote on a host without pull requests has the branch only: the pull request
        // chosen on the first, then that remote, panicked
        let links = vec![
            link("origin", "Branch", "https://h/o/r/tree/b"),
            link("origin", "Pull request", "https://h/o/r/compare/b"),
            link("up", "Branch", "https://g/u/r/tree/b"),
        ];
        let mut dialog = GitDialog::open_link(links, LinkAction::Open);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        press(&mut dialog, UserEvent::NavigateUp);
        press(&mut dialog, UserEvent::Select);
        assert_eq!(dialog.summary(), "up has no Pull request page");
        assert!(matches!(
            press(&mut dialog, UserEvent::Confirm),
            DialogOutcome::Error(_)
        ));
        // one link, to confirm
        let mut dialog = GitDialog::open_link(
            vec![link("origin", "Commit", "https://h/x")],
            LinkAction::Open,
        );
        assert!(dialog.fields.is_empty());
        assert_eq!(
            opened(press(&mut dialog, UserEvent::Confirm)),
            ("https://h/x".into(), LinkAction::Open)
        );
    }

    #[test]
    fn test_trigger_key_runs() {
        // pressing the key opening the popup again runs it
        let mut dialog = GitDialog::remote(RemoteAction::Pull, info()).unwrap();
        let task = run(press(&mut dialog, UserEvent::Pull));
        assert_eq!(task.running, "Pulling origin/main");
        // the sidebar shows it beside the checked-out branch
        let status = task.branch_status.unwrap();
        assert_eq!((status.branch.as_str(), status.short), ("main", "↓"));
        let mut dialog = GitDialog::remote(RemoteAction::Fetch, info()).unwrap();
        assert!(matches!(
            press(&mut dialog, UserEvent::Push),
            DialogOutcome::None
        ));
        // like enter, it goes to a required field left empty instead of failing
        let mut dialog = GitDialog::remote(RemoteAction::Push, info()).unwrap();
        dialog.selected = 2;
        dialog.fields[2].1 = Field::text("", vec![], Need::Required);
        assert!(matches!(
            press(&mut dialog, UserEvent::Push),
            DialogOutcome::None
        ));
        assert!(dialog.editing);

        // space toggles a field that can be: the next choice, the next option of a text field,
        // a checkbox; else it types, like e
        let mut dialog = GitDialog::remote(RemoteAction::Pull, info()).unwrap();
        press(&mut dialog, UserEvent::Select);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            args(&dialog),
            "pull --rebase --no-autostash fork refs/heads/topic"
        );
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            args(&dialog),
            "pull --rebase=merges --no-autostash fork refs/heads/topic"
        );
        press(&mut dialog, UserEvent::NavigateUp);
        press(&mut dialog, UserEvent::NavigateUp);
        press(&mut dialog, UserEvent::NavigateLeft);
        press(&mut dialog, UserEvent::NavigateDown);
        // origin has two branches to go through
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            args(&dialog),
            "pull --rebase=merges --no-autostash origin refs/heads/dev"
        );
        assert!(!dialog.editing);
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            args(&dialog),
            "pull --rebase=merges --no-autostash origin refs/heads/main"
        );
        // a branch to pull is chosen, not typed
        press(&mut dialog, UserEvent::DialogEdit);
        assert!(!dialog.editing);
        // while typing, the key opening the popup is typed
        let mut dialog = GitDialog::remote(RemoteAction::Push, info()).unwrap();
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::DialogEdit);
        assert!(dialog.editing);
        let typed = KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE);
        dialog.handle_key(Some(UserEvent::Push), typed);
        assert!(dialog.editing);
        assert!(args(&dialog).ends_with("mainP"), "{}", args(&dialog));
    }

    // The push popup starts where the config pushes: the branch's own remote, else the one of all
    // branches, else the upstream's; and at the branch of the same name by `push.default`.
    #[test]
    fn test_push_follows_config() {
        let fork = || Some("fork".to_string());
        let pushes = |info| args(&GitDialog::remote(RemoteAction::Push, info).unwrap());
        assert_eq!(
            pushes(info()),
            "push origin refs/heads/main:refs/heads/main"
        );
        let to_fork = "push fork refs/heads/main:refs/heads/main";
        let of_all = RemoteInfo {
            push_default_remote: fork(),
            ..info()
        };
        assert_eq!(pushes(of_all), to_fork);
        let mut own = info();
        own.push_default_remote = Some("origin".into());
        own.push_remotes.insert("main".into(), "fork".into());
        assert_eq!(pushes(own), to_fork);
        // gone, or a URL: the popup says git would push there, for the branches it applies to
        let mut gone = info();
        gone.push_default_remote = Some("git@host:me/repo".into());
        gone.push_remotes.insert("topic".into(), "fork".into());
        let mut dialog = GitDialog::remote(RemoteAction::Push, gone.clone()).unwrap();
        let warning = dialog.warning().unwrap();
        assert!(warning.contains("goes to remote.pushDefault,"), "{warning}");
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(dialog.warning(), None);
        assert_eq!(pushes(gone), "push origin refs/heads/main:refs/heads/main");

        let mut other_name = info();
        other_name.upstreams.get_mut("main").unwrap().branch = "trunk".into();
        let upstream = "push origin refs/heads/main:refs/heads/trunk";
        assert_eq!(pushes(other_name.clone()), upstream);
        other_name.pushes_same_name = true;
        let same = "push origin refs/heads/main:refs/heads/main";
        assert_eq!(pushes(other_name), same);
    }

    // An option git can't do here can be picked by the config: it is crossed out, says why, and
    // doesn't run, until another is chosen.
    #[test]
    fn test_impossible_options_crossed_out() {
        let config = MergeConfig {
            fast_forward: FastForward::Only,
            ..Default::default()
        };
        let merge = GitDialog::merge("main", "side".into(), "side", config, false);
        let pull = RemoteInfo {
            pull_type: PullType::Rebase,
            keeps_merges: true,
            ..info()
        };
        let mut pull = GitDialog::remote(RemoteAction::Pull, pull).unwrap();
        pull.selected = 2;
        for (mut dialog, option) in [(merge, "Fast-forward only"), (pull, "Rebase")] {
            let crossed_out = |dialog: &GitDialog| {
                let ctx = crate::test_support::ui::test_ctx();
                let area = Rect::new(0, 0, 100, 30);
                let mut buf = Buffer::empty(area);
                GitDialogWidget::new(dialog, &ctx).render(area, &mut buf);
                let cells = buf.content().iter();
                let crossed =
                    cells.filter(|c| c.modifier.contains(ratatui::style::Modifier::CROSSED_OUT));
                crossed.map(|c| c.symbol()).collect::<String>()
            };
            assert_eq!(crossed_out(&dialog), option);
            assert!(!dialog.can_run());
            let outcome = press(&mut dialog, UserEvent::Confirm);
            assert!(matches!(outcome, DialogOutcome::Error(_)), "{outcome:?}");
            press(&mut dialog, UserEvent::NavigateRight);
            assert_eq!(crossed_out(&dialog), "");
            assert!(dialog.can_run());
        }
    }

    // What was staged is restored by `stash.index`, unless unchecked.
    #[test]
    fn test_apply_stash_index_follows_config() {
        for (by_config, starts, toggled) in [
            (
                false,
                "stash apply stash@{0}",
                "stash apply --index stash@{0}",
            ),
            (
                true,
                "stash apply stash@{0}",
                "stash apply --no-index stash@{0}",
            ),
        ] {
            let mut dialog = GitDialog::apply_stash("stash@{0}", "m", "abc".into(), by_config);
            assert!(matches!(dialog.fields[0].1, Field::Check(checked) if checked == by_config));
            assert_eq!(args(&dialog), starts);
            press(&mut dialog, UserEvent::Select);
            assert_eq!(args(&dialog), toggled);
        }
    }

    #[test]
    fn test_pull_options() {
        let mut dialog = GitDialog::remote(RemoteAction::Pull, info()).unwrap();
        // pull.rebase is set
        assert_eq!(
            args(&dialog),
            "pull --rebase --no-autostash origin refs/heads/main"
        );

        // the branch follows the remote: none is chosen on one the upstream isn't on
        press(&mut dialog, UserEvent::NavigateLeft);
        assert_eq!(
            dialog.command().unwrap().unwrap_err(),
            "Choose the branch to pull"
        );
        assert!(!dialog.can_run());
        // confirming goes to it instead of running, though it has a single one to choose
        press(&mut dialog, UserEvent::Confirm);
        assert_eq!((dialog.selected, dialog.editing), (1, false));
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(
            args(&dialog),
            "pull --rebase --no-autostash fork refs/heads/topic"
        );
        press(&mut dialog, UserEvent::NavigateUp);
        press(&mut dialog, UserEvent::NavigateRight);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(
            args(&dialog),
            "pull --rebase --no-autostash origin refs/heads/dev"
        );

        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            args(&dialog),
            "pull --rebase=merges --autostash origin refs/heads/dev"
        );

        let outcome = press(&mut dialog, UserEvent::Confirm);
        assert_eq!(run(outcome).running, "Pulling origin/dev");
    }

    // A full name typed as the branch to push to is taken as it is, as git takes it; a short one
    // is a branch. The full one used to get refs/heads/ before it again.
    #[test]
    fn test_push_to_a_full_name_typed() {
        let mut dialog = GitDialog::remote(RemoteAction::Push, info()).unwrap();
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::DialogEdit);
        dialog.handle_key(None, key(KeyCode::End));
        for _ in 0.."main".len() {
            dialog.handle_key(None, key(KeyCode::Backspace));
        }
        for c in "refs/heads/release".chars() {
            dialog.handle_key(None, key(KeyCode::Char(c)));
        }
        dialog.handle_key(None, key(KeyCode::Enter));
        assert_eq!(
            args(&dialog),
            "push origin refs/heads/main:refs/heads/release"
        );
        // said by the branch's name, as a short one typed is
        let outcome = press(&mut dialog, UserEvent::Confirm);
        assert_eq!(run(outcome).running, "Pushing main to origin/release");
    }

    // tag.gpgSign refused a tag without a message, and merge.ff=false a squash.
    #[test]
    fn test_tag_and_squash_whatever_the_config() {
        use crate::{git::run_task, test_support::git::GitRepository};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("one", "2024-01-01");
        repo.checkout_b("side");
        std::fs::write(path.join("f"), "side\n").unwrap();
        repo.add(&["f"]);
        repo.commit("side", "2024-01-02");
        repo.checkout("master");
        git(path, &["config", "tag.gpgSign", "true"]);
        git(path, &["config", "merge.ff", "false"]);

        let mut dialog = GitDialog::create_tag(
            StartPoint::Ref(NamedRef::Branch("master".into())),
            Need::Optional,
        );
        git(path, &["config", "tag.gpgSign", "false"]);
        dialog.handle_key(None, key(KeyCode::Char('v')));
        let run = |dialog: &GitDialog| run_task(path, &dialog.command().unwrap().unwrap());
        assert_eq!(run(&dialog), Ok(()));

        let mut dialog = GitDialog::merge(
            "master",
            "side".into(),
            "side",
            MergeConfig::default(),
            true,
        );
        for _ in 0..3 {
            press(&mut dialog, UserEvent::NavigateRight);
        }
        assert_eq!(args(&dialog), "merge --ff --squash side");
        assert_eq!(run(&dialog), Ok(()));
        assert_eq!(git(path, &["diff", "--cached", "--name-only"]), "f\n");
    }

    // A branch made from a remote one of another name doesn't track it: a push would go there.
    #[test]
    fn test_new_branch_tracks_only_its_own_name() {
        let remotes = ["origin".to_string()];
        let on = |name: &str, typed: &str| {
            let from = NamedRef::RemoteBranch(name.into());
            let mut dialog =
                GitDialog::create_branch_from(from, vec!["dev".into()], &remotes, Tracks::SameName);
            for c in typed.chars() {
                dialog.handle_key(None, key(KeyCode::Char(c)));
            }
            dialog
        };
        assert_eq!(
            args(&on("origin/main", "topic")),
            "checkout --no-track -b topic refs/remotes/origin/main"
        );
        assert_eq!(
            args(&on("origin/a/b", "a/b")),
            "checkout -b a/b refs/remotes/origin/a/b"
        );
        assert_eq!(
            args(&on("origin/a/b", "b")),
            "checkout --no-track -b b refs/remotes/origin/a/b"
        );
        // from the local branch chosen instead
        let mut dialog = on("origin/main", "topic");
        dialog.editing = false;
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(args(&dialog), "checkout -b topic refs/heads/dev");
    }

    // Pushing needs a local branch, and a branch to push to: the popup is refused without the
    // one, its command without the other.
    #[test]
    fn test_push_refused_without_its_branches() {
        let none = RemoteInfo {
            branches: vec![],
            ..info()
        };
        let refused = GitDialog::remote(RemoteAction::Push, none).err();
        assert_eq!(refused.as_deref(), Some("No local branches to push"));
        let mut dialog = GitDialog::remote(RemoteAction::Push, info()).unwrap();
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::DialogEdit);
        dialog.handle_key(None, key(KeyCode::End));
        for _ in 0.."main".len() {
            dialog.handle_key(None, key(KeyCode::Backspace));
        }
        dialog.handle_key(None, key(KeyCode::Enter));
        let refused = dialog.command().unwrap().unwrap_err();
        assert_eq!(refused, "Choose a branch to push to");
    }

    #[test]
    fn test_push_options() {
        let mut dialog = GitDialog::remote(RemoteAction::Push, info()).unwrap();
        assert_eq!(args(&dialog), "push origin refs/heads/main:refs/heads/main");

        // a branch without an upstream is pushed under its own name, and tracks it
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(
            args(&dialog),
            "push --set-upstream origin refs/heads/topic:refs/heads/topic"
        );

        // type another name for the remote branch
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::DialogEdit);
        assert!(dialog.editing);
        dialog.handle_key(None, key(KeyCode::Char('2')));
        dialog.handle_key(None, key(KeyCode::Enter));
        assert!(!dialog.editing);

        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        assert_eq!(
            args(&dialog),
            "push --force-with-lease --force-if-includes --tags --set-upstream origin refs/heads/topic:refs/heads/topic2"
        );
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        assert!(args(&dialog)
            .starts_with("push --force-with-lease --force-if-includes --tags --no-verify "));
    }

    #[test]
    fn test_graph_commands() {
        let mut dialog = GitDialog::rebase(
            "main",
            "feature".into(),
            "feature",
            true,
            Between::default(),
        );
        assert_eq!(args(&dialog), "rebase --autostash feature");
        press(&mut dialog, UserEvent::Select);
        assert_eq!(args(&dialog), "rebase --no-autostash feature");

        let mut dialog = GitDialog::merge(
            "main",
            "feature".into(),
            "feature",
            MergeConfig::default(),
            true,
        );
        assert_eq!(args(&dialog), "merge --ff --no-edit feature");
        for _ in 0..4 {
            press(&mut dialog, UserEvent::NavigateRight);
        }
        assert_eq!(args(&dialog), "merge --no-ff --no-commit feature");

        let targets = vec![
            CheckoutTarget::Branch("feature".into()),
            CheckoutTarget::Detach {
                revision: "a".repeat(40),
                label: "aaaaaaa".into(),
            },
        ];
        let mut dialog = GitDialog::checkout(targets);
        assert_eq!(args(&dialog), "checkout feature");
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateRight);
        assert!(dialog.command().unwrap().unwrap().stash);
        press(&mut dialog, UserEvent::NavigateRight);
        assert_eq!(args(&dialog), "checkout --force feature");
        assert!(dialog.warning().is_some());

        let mut dialog = GitDialog::cherry_pick("main", vec![commit('a'), commit('b')]);
        press(&mut dialog, UserEvent::Select);
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::Select);
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        assert_eq!(args(&dialog), format!("cherry-pick -x --no-commit {a} {b}"));
        assert_eq!(
            dialog.summary(),
            "git cherry-pick -x --no-commit aaaaaaa bbbbbbb"
        );

        let dialog = GitDialog::revert("main", vec![commit('b')]);
        assert_eq!(args(&dialog), format!("revert --no-edit {b}"));

        let mut dialog = GitDialog::reset("main", commit('a'), None);
        assert_eq!(args(&dialog), format!("reset --mixed {a}"));
        press(&mut dialog, UserEvent::NavigateLeft);
        assert_eq!(args(&dialog), format!("reset --hard {a}"));

        let dialog = GitDialog::squash("main", vec![commit('b')], None, true);
        let task = dialog.command().unwrap().unwrap();
        assert_eq!(
            args(&dialog),
            "rebase -i --no-autosquash --autostash --root"
        );
        assert!(task.env.iter().any(|(k, v)| k == "GIT_SEQUENCE_EDITOR"
            && v.contains(&format!("sed -i.bak -E -e 's/^(pick|p) {b} /squash {b} /'"))));
    }

    // Runs git in the repository, returning what it printed.
    fn test_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "t"]);
        git(path, &["config", "user.email", "t@t"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        for n in 1..=4 {
            std::fs::write(path.join("f"), format!("{n}\n")).unwrap();
            git(path, &["add", "f"]);
            git(path, &["commit", "-q", "-m", &format!("c{n}")]);
        }
        dir
    }

    #[test]
    fn test_squash_runs() {
        let dir = test_repo();
        let path = dir.path();
        let rev = |r: &str| git(path, &["rev-parse", r]).trim().to_string();
        let commits = vec![DialogCommit {
            hash: rev("HEAD~1").as_str().into(),
            line: String::new(),
        }];
        // c3 into c2, rebasing after c1
        let dialog = GitDialog::squash("main", commits, Some(rev("HEAD~3")), true);
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();

        let log = git(path, &["log", "--format=%s"]);
        assert_eq!(log, "c4\nc2\nc1\n");
        let message = git(path, &["log", "-1", "--format=%B", "HEAD~1"]);
        assert!(
            message.contains("c2") && message.contains("c3"),
            "{message}"
        );
    }

    // A commit made after the popup opened isn't dropped by the reset: HEAD isn't what was shown.
    #[test]
    fn test_reset_refused_once_head_moved() {
        let dir = test_repo();
        let path = dir.path();
        let rev = |r: &str| git(path, &["rev-parse", r]).trim().to_string();
        let commit = DialogCommit {
            hash: rev("HEAD~1").as_str().into(),
            line: String::new(),
        };
        let dialog = GitDialog::reset("main", commit, Some(rev("HEAD").as_str().into()));
        std::fs::write(path.join("f"), "new\n").unwrap();
        git(path, &["commit", "-q", "-am", "made meanwhile"]);
        let head = rev("HEAD");
        let err = crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap_err();
        assert!(err.contains("changed meanwhile"), "{err}");
        assert_eq!(rev("HEAD"), head);
    }

    // Popping a stash that stops on conflicts keeps it, its changes not lost.
    // A branch that moved after the popup opened isn't deleted: the commits it gained would go
    // without the warning.
    #[test]
    fn test_delete_refused_once_the_branch_moved() {
        let dir = test_repo();
        let path = dir.path();
        git(path, &["branch", "feat"]);
        let tip = git(path, &["rev-parse", "feat"]);
        let dialog = GitDialog::delete_branches(
            vec![("feat".into(), tip.trim().into())],
            Unmerged::default(),
            vec![],
        );
        let new = git(
            path,
            &["commit-tree", "-m", "new", "HEAD^{tree}", "-p", "HEAD"],
        );
        git(path, &["update-ref", "refs/heads/feat", new.trim()]);
        let err = crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap_err();
        assert!(err.contains("changed meanwhile"), "{err}");
        assert!(git(path, &["branch", "--list", "feat"]).contains("feat"));
    }

    // A remote branch someone pushed to since the last fetch isn't deleted: their commits would go
    // unseen.
    #[test]
    fn test_remote_delete_refused_once_the_branch_moved() {
        let dir = test_repo();
        let path = dir.path();
        let remote = dir.path().join("remote.git");
        git(path, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(path, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(path, &["push", "-q", "origin", "HEAD:refs/heads/feat"]);
        git(path, &["fetch", "-q", "origin"]);
        // pushed meanwhile, from elsewhere
        let new = git(
            path,
            &["commit-tree", "-m", "theirs", "HEAD^{tree}", "-p", "HEAD"],
        );
        let refspec = format!("{}:refs/heads/feat", new.trim());
        git(path, &["push", "-q", remote.to_str().unwrap(), &refspec]);
        // the last fetch saw the branch before that
        git(path, &["update-ref", "refs/remotes/origin/feat", "HEAD"]);
        let branch = RemoteBranch {
            remote: "origin".into(),
            branch: "feat".into(),
        };
        let dialog = GitDialog::delete_remote_branches(vec![branch]);
        let task = dialog.command().unwrap().unwrap();
        assert!(crate::git::run_task(path, &task).is_err());
        let left = git(
            path,
            &["ls-remote", remote.to_str().unwrap(), "refs/heads/feat"],
        );
        assert!(left.starts_with(new.trim()), "{left}");
        // once fetched, it goes
        git(path, &["fetch", "-q", "origin"]);
        crate::git::run_task(path, &task).unwrap();
        assert!(git(
            path,
            &["ls-remote", remote.to_str().unwrap(), "refs/heads/feat"]
        )
        .is_empty());
    }

    // A stash pushed after the popup opened makes its name another stash: nothing is applied.
    #[test]
    fn test_apply_refused_once_the_stashes_moved() {
        let dir = test_repo();
        let path = dir.path();
        std::fs::write(path.join("f"), "mine\n").unwrap();
        git(path, &["stash", "-q", "-m", "mine"]);
        let target = git(path, &["rev-parse", "stash@{0}"]);
        let dialog = GitDialog::apply_stash("stash@{0}", "mine", target.trim().into(), false);
        std::fs::write(path.join("f"), "other\n").unwrap();
        git(path, &["stash", "-q", "-m", "other"]);
        let err = crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap_err();
        assert!(err.contains("changed meanwhile"), "{err}");
        assert_eq!(
            git(path, &["stash", "list", "--format=%s"]).lines().count(),
            2
        );
    }

    #[test]
    fn test_pop_stopping_on_conflicts_keeps_the_stash() {
        let dir = test_repo();
        let path = dir.path();
        std::fs::write(path.join("f"), "stashed\n").unwrap();
        git(path, &["stash", "-q"]);
        std::fs::write(path.join("f"), "committed\n").unwrap();
        git(path, &["commit", "-qam", "c5"]);

        let target = git(path, &["rev-parse", "stash@{0}"]);
        let mut dialog =
            GitDialog::apply_stash("stash@{0}", "On main: c4", target.trim().into(), false);
        // the second check: pop
        dialog.handle_key(Some(UserEvent::NavigateDown), key(KeyCode::Null));
        dialog.handle_key(Some(UserEvent::NavigateRight), key(KeyCode::Null));
        let task = dialog.command().unwrap().unwrap();
        assert!(task.commands[0].args.contains(&"pop".to_string()));
        assert!(crate::git::run_task(path, &task).is_err());

        assert_eq!(git(path, &["stash", "list"]).lines().count(), 1);
        let stashed = git(path, &["show", "stash@{0}:f"]);
        assert_eq!(stashed, "stashed\n");
    }

    // A hard reset to the selected commit moves the branch there, its changes gone.
    #[test]
    fn test_hard_reset_runs() {
        let dir = test_repo();
        let path = dir.path();
        let target = git(path, &["rev-parse", "HEAD~2"]).trim().to_string();
        std::fs::write(path.join("f"), "uncommitted\n").unwrap();

        let commit = DialogCommit {
            hash: target.as_str().into(),
            line: String::new(),
        };
        let head = git(path, &["rev-parse", "HEAD"]).trim().into();
        let mut dialog = GitDialog::reset("main", commit, Some(head));
        // mixed, soft, hard
        for _ in 0..2 {
            dialog.handle_key(Some(UserEvent::NavigateRight), key(KeyCode::Null));
        }
        let task = dialog.command().unwrap().unwrap();
        assert!(task.commands[0].args.contains(&"--hard".to_string()));
        crate::git::run_task(path, &task).unwrap();

        assert_eq!(git(path, &["rev-parse", "HEAD"]).trim(), target);
        assert_eq!(std::fs::read_to_string(path.join("f")).unwrap(), "2\n");
    }

    // A force push replaces the branch on the remote with the one rewritten here, but only as it
    // was last fetched: a commit pushed from elsewhere since is kept, the push refused.
    #[test]
    fn test_force_push_keeps_commits_pushed_elsewhere() {
        let dir = test_repo();
        let path = dir.path();
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        let remote_arg = remote.to_str().unwrap();
        git(
            root.path(),
            &["init", "-q", "--bare", "-b", "main", remote_arg],
        );
        git(path, &["remote", "add", "origin", remote_arg]);
        git(path, &["push", "-q", "-u", "origin", "main"]);
        let remote_head = || git(&remote, &["rev-parse", "main"]).trim().to_string();
        let force_push = || {
            let repository =
                crate::git::Repository::load(path, crate::git::SortCommit::Chronological, None)
                    .unwrap();
            let mut dialog =
                GitDialog::remote(RemoteAction::Push, repository.remote_info()).unwrap();
            // the branch, the remote, the branch on it, the tags, then force
            for _ in 0..4 {
                press(&mut dialog, UserEvent::NavigateDown);
            }
            press(&mut dialog, UserEvent::Select);
            let task = dialog.command().unwrap().unwrap();
            assert!(task.commands[0]
                .args
                .contains(&"--force-with-lease".to_string()));
            crate::git::run_task(path, &task)
        };

        // the last commit rewritten: pushed over the one on the remote
        git(path, &["commit", "-q", "--amend", "-m", "c4 again"]);
        force_push().unwrap();
        assert_eq!(remote_head(), git(path, &["rev-parse", "HEAD"]).trim());

        // a commit pushed from another clone, not fetched here: kept
        let other = root.path().join("other");
        git(
            root.path(),
            &["clone", "-q", remote_arg, other.to_str().unwrap()],
        );
        git(&other, &["config", "user.name", "o"]);
        git(&other, &["config", "user.email", "o@o"]);
        git(&other, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
        git(&other, &["push", "-q", "origin", "main"]);
        let theirs = remote_head();
        git(path, &["commit", "-q", "--amend", "-m", "c4 once more"]);
        assert!(force_push().is_err());
        assert_eq!(remote_head(), theirs);
    }

    // Pull, push and the upstream name the branch in full: by its short name, git took a tag of
    // the same name on the remote (pulling the tag, pushing onto it), or a local branch named like
    // the remote branch as the upstream.
    #[test]
    fn test_branch_named_in_full_beside_a_tag_of_its_name() {
        let dir = test_repo();
        let path = dir.path();
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        let remote_arg = remote.to_str().unwrap();
        git(
            root.path(),
            &["init", "-q", "--bare", "-b", "main", remote_arg],
        );
        git(path, &["remote", "add", "origin", remote_arg]);
        git(path, &["push", "-q", "-u", "origin", "main"]);
        let load = || {
            crate::git::Repository::load(path, crate::git::SortCommit::Chronological, None).unwrap()
        };
        let rev = |dir: &std::path::Path, r: &str| git(dir, &["rev-parse", r]).trim().to_string();

        // pull: branch v2 one commit ahead on the remote, a tag v2 on the commit before
        git(
            path,
            &[
                "push",
                "-q",
                "origin",
                "HEAD~1:refs/heads/v2",
                "HEAD~1:refs/tags/v2",
            ],
        );
        git(path, &["fetch", "-q", "origin"]);
        git(
            path,
            &["checkout", "-q", "-b", "v2", "--track", "origin/v2"],
        );
        let other = root.path().join("other");
        git(
            root.path(),
            &[
                "clone",
                "-q",
                "-b",
                "v2",
                remote_arg,
                other.to_str().unwrap(),
            ],
        );
        git(
            &other,
            &[
                "-c",
                "user.name=o",
                "-c",
                "user.email=o@o",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "theirs",
            ],
        );
        git(
            &other,
            &["push", "-q", "origin", "refs/heads/v2:refs/heads/v2"],
        );
        let dialog = GitDialog::remote(RemoteAction::Pull, load().remote_info()).unwrap();
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();
        assert_eq!(rev(path, "HEAD"), rev(&remote, "refs/heads/v2"));
        // the remote branch moved along, as by its short name
        assert_eq!(rev(path, "refs/remotes/origin/v2"), rev(path, "HEAD"));

        // push: the remote has a tag rel only, the branch rel is created beside it
        git(path, &["push", "-q", "origin", "main:refs/tags/rel"]);
        git(path, &["checkout", "-q", "-b", "rel", "main"]);
        git(path, &["commit", "-q", "--allow-empty", "-m", "rel"]);
        let dialog = GitDialog::remote(RemoteAction::Push, load().remote_info()).unwrap();
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();
        assert_eq!(rev(&remote, "refs/heads/rel"), rev(path, "rel"));

        // the upstream: a local branch named origin/main beside the remote branch
        git(path, &["branch", "origin/main"]);
        let mut dialog = GitDialog::edit_branch("v2", None, vec!["origin/main".into()]);
        dialog.handle_key(None, key(KeyCode::Esc));
        press(&mut dialog, UserEvent::NavigateDown);
        press(&mut dialog, UserEvent::NavigateRight);
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();
        assert_eq!(git(path, &["config", "branch.v2.remote"]).trim(), "origin");
        assert_eq!(
            git(path, &["config", "branch.v2.merge"]).trim(),
            "refs/heads/main"
        );
    }

    // Dropping a stash checks it is still the one the popup named: a stash pushed meanwhile, from
    // outside the app, used to renumber them, the one after it dropped instead.
    #[test]
    fn test_drop_refused_once_the_stashes_moved() {
        let dir = test_repo();
        let path = dir.path();
        let stash = |text: &str| {
            std::fs::write(path.join("f"), text).unwrap();
            git(path, &["stash", "-q"]);
        };
        stash("kept\n");
        let target = git(path, &["rev-parse", "stash@{0}"]).trim().to_string();
        let shown = crate::git::Stash {
            name: "stash@{0}".into(),
            message: "kept".into(),
            target: target.as_str().into(),
        };
        let task = GitDialog::drop_stashes(vec![shown])
            .command()
            .unwrap()
            .unwrap();

        stash("pushed meanwhile\n");
        assert!(crate::git::run_task(path, &task).is_err());
        assert_eq!(git(path, &["stash", "list"]).lines().count(), 2);
        assert_eq!(git(path, &["rev-parse", "stash@{1}"]).trim(), target);

        // as it was: dropped
        git(path, &["stash", "drop", "-q"]);
        crate::git::run_task(path, &task).unwrap();
        assert_eq!(git(path, &["stash", "list"]), "");
    }

    #[test]
    fn test_checkout_stashes_and_reapplies() {
        let dir = test_repo();
        let path = dir.path();
        git(path, &["branch", "old", "HEAD~1"]);
        std::fs::write(path.join("untracked"), "x").unwrap();

        let targets = vec![CheckoutTarget::Branch("old".into())];
        let mut dialog = GitDialog::checkout(targets);
        dialog.handle_key(Some(UserEvent::NavigateDown), key(KeyCode::Null));
        dialog.handle_key(Some(UserEvent::NavigateRight), key(KeyCode::Null));
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();

        assert_eq!(git(path, &["branch", "--show-current"]).trim(), "old");
        assert!(path.join("untracked").exists());
        assert_eq!(git(path, &["stash", "list"]), "");
    }
}
