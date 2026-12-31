use std::{
    collections::VecDeque,
    io::{self, Write},
    rc::Rc,
    sync::{mpsc::RecvTimeoutError, Arc},
    time::{Duration, Instant},
};

use ratatui::{
    backend::Backend,
    crossterm::{
        event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
        SynchronizedUpdate,
    },
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
    DefaultTerminal, Frame, Terminal,
};
use rustc_hash::FxHashSet;
use unicode_width::UnicodeWidthStr;

use crate::{
    background::{self, drop_elsewhere, shows_loading, Cancel, Job, Loads},
    browse::{self, LinkAction, LinkTarget},
    config::{CursorType, InitialSelection},
    context::AppContext,
    event::{AppEvent, EventController, Sender},
    external::{copy_to_clipboard, exec_interactive},
    git::{
        read_head_commit, refs_snapshot, run_task, set_short_hash_len, AfterTask, CommitHash,
        FileBlameResult, FileHistoryResult, FileRevision, FilesSnapshot, GitCommand, GitTask, Head,
        LoadOptions, Loaded, NamedRef, PushRefusal, RemoteBranch, RemoteInfo, Repository, Rev,
        RunningTask,
    },
    graph::{merges_hiding, Fold, GraphImageManager, GraphImages, GraphLayout},
    graph_commands::{
        branches_at, commit_command_works, graph_command, moves_head, ref_graph_command, Compare,
        GraphCommand,
    },
    kept_message,
    keybind::{keys_to_string, KeyHint, Scope, SequenceMatch, UserEvent},
    keys::{register_moving_keys, Availability, KeyList, Keys},
    layout::{
        fit_size, Closes, Direction, Edge, Hit, Panel, RowMap, Size, Target, Thumb, ZoomPanel,
    },
    pointer::{Cell, Gesture, OnPicks, Pointer},
    ref_commands::{diff_refs, ref_command, ref_command_applies},
    search::{SearchKind, SearchOutcome},
    view::{
        is_counted, query_or_search_status, register_graph_commands, BlameView, CopyForm,
        DetailFocus, DetailQueries, FileHistory, HelpView, LocalChangesSnapshot,
        RefreshViewContext, Reselect, TimelineView, TreeViews, View, ViewKind,
    },
    widget::{
        action_menu::{left_out_of_menu, ActionMenu, MenuEntry, MenuOutcome},
        command_log::{CommandLog, CommandLogState},
        commit_list::{CommitListState, Dimming, FilterNote},
        commit_tabs::DetailTab,
        file_tree::TreeView,
        git_dialog::{
            DialogHit, DialogOutcome, GitDialog, GitDialogWidget, RemoteAction, RemoteFrom,
        },
        keys_popup::KeysPopup,
        local_changes::LocalChangesState,
        notices::{push_notice, render_notices, Notice},
        ref_list::{RefList, RefListState, RefSection, RefSelection, SidebarMode},
        style::{
            badge, dim, key_hints, render_close_button, spinner, KeyLabel, LEFT_CAP, RIGHT_CAP,
            SPINNER_RATE,
        },
        tree_query::{type_query, typing_keys, QueryKind, SearchDirection, Toward},
    },
};

#[derive(Debug, Default)]
enum StatusLine {
    #[default]
    None,
    Input {
        message: String,
        cursor_byte_index: usize,
        outcome: Option<SearchOutcome>,
    },
    SearchResult {
        outcome: SearchOutcome,
        options: String,
    },
    NotificationSuccess(String),
}

// How the app starts, from the command line: on the local changes page; on which commit; and
// fetching the remotes, which the tests leave out, see `fetch_on_launch`.
#[derive(Clone, Copy)]
pub struct Launch {
    pub page: StartPage,
    pub selection: InitialSelection,
    pub fetch: bool,
}

// The page the app opens on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StartPage {
    Graph,
    LocalChanges,
}

// The longest the fetch on launch runs, for a remote that never answers; long enough for a big
// first fetch over a slow link, which would otherwise start over on each launch.
const LAUNCH_FETCH_TIMEOUT: Duration = Duration::from_secs(300);

// How long the fetch, pull and push popups wait for their key to be pressed again before showing,
// as a double press runs the command right away.
const QUICK_RUN_DELAY: Duration = Duration::from_millis(200);

// What the app is made from: at the start, with the older commits loading when it shows the newest
// only, see `load_whole`; or again, from its shell and what its view showed.
pub enum Before {
    Start(Option<WholeLoad>),
    App(Box<AppShell>, Box<RefreshViewContext>),
}

// The whole history loading since the start, while the app shows the newest commits.
#[derive(Debug)]
pub struct WholeLoad {
    started: Instant,
    cancel: Cancel,
}

impl WholeLoad {
    // Loads all of the repository of `options` on another thread, for the app to land as it does a
    // reload, see `App::land_reload`: sent as the first of them.
    pub fn start(options: LoadOptions, tx: Sender) -> Self {
        let cancel = Cancel::default();
        let started = Instant::now();
        spawn_load(
            options,
            None,
            Default::default(),
            None,
            0,
            cancel.clone(),
            tx,
        );
        WholeLoad { started, cancel }
    }

    // No longer needed, there being no more commits than the app shows.
    pub fn stop(self) {
        self.cancel.cancel();
    }
}

// Loads the repository and lays its graph out on another thread, see `load_laid_out`, sending the
// result as the reload `generation`.
fn spawn_load(
    options: LoadOptions,
    revisions: Option<Vec<String>>,
    folded: FxHashSet<CommitHash>,
    before: Option<Arc<Repository>>,
    generation: u64,
    cancel: Cancel,
    tx: Sender,
) {
    std::thread::spawn(move || {
        let spinning = spin(tx.clone());
        let revisions = revisions.as_deref();
        let result = load_laid_out(&options, revisions, &folded, before.as_deref(), &cancel)
            .map(|(loaded, layout)| Box::new(Reloaded { loaded, layout }))
            .map_err(|error| ReloadFailed {
                error,
                refs_snapshot: before
                    .as_ref()
                    .and_then(|before| refs_snapshot(before.path(), before.git_files()).ok()),
            });
        // maybe the last of it, freed here, off the thread drawing
        drop(before);
        drop(spinning);
        // the app may have quit meanwhile
        tx.try_send(AppEvent::Reloaded { generation, result });
    });
}

pub enum Ret {
    Quit,
    // the repository reloaded in the background, to show the view of the context again on, see
    // `App::start_reload`
    Reload {
        context: Box<RefreshViewContext>,
        repository: Box<Repository>,
        // its graph, laid out on that thread too
        layout: Box<GraphLayout>,
        // see `Ret::Regraph`
        images: Option<GraphImages>,
    },
    // draw the graph again as laid out after folding a merge, see `App::start_regraph`
    Regraph {
        context: Box<RefreshViewContext>,
        layout: Box<GraphLayout>,
        // those of the rows drawn the same are kept, see `GraphImageManager::with_images`
        images: Option<GraphImages>,
    },
}

mod status_bar;

// Loads the repository of `options` with the history of `revisions` (None: all of it), and lays
// its graph out with the `folded` merges: when the app reloads, on another thread,
// stopping once `cancel` says so. `before` is the repository a reload replaces, whose commits it
// shares, see `Repository::load_scoped`.
pub fn load_laid_out(
    options: &LoadOptions,
    revisions: Option<&[String]>,
    folded: &FxHashSet<CommitHash>,
    before: Option<&Repository>,
    cancel: &Cancel,
) -> Result<(Loaded, GraphLayout), String> {
    let loaded = options.load(revisions, before, cancel)?;
    if cancel.is_cancelled() {
        return Err("reload stopped".into());
    }
    let (Loaded::Repository(repository) | Loaded::RefsGone(repository)) = &loaded;
    let layout = GraphLayout::calc(
        repository,
        options.primary_branch.as_deref(),
        folded,
        cancel,
    )
    .ok_or("reload stopped")?;
    Ok((loaded, layout))
}

// The longest the events waiting are handled for before drawing, see `App::run`.
const MAX_BATCH: Duration = Duration::from_millis(100);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PendingClear {
    #[default]
    None,
    ViewImages,
    Screen,
}

// What the last frame showed, see `App::frame_clear`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameLayout {
    view: ViewKind,
    sidebar_collapsed: bool,
    // the sizes of the panels, see `PanelLayout`
    panels: u64,
    zoomed: Option<ZoomPanel>,
}

#[derive(Debug, Default)]
struct AppStatus {
    status_line: StatusLine,
    // the keys pressed so far of a key sequence, like "]" of "]m"
    pending_keys: Vec<KeyEvent>,
    // the keys pressed while what they act on loads, in order, see `App::run_kept`
    kept: VecDeque<Kept>,
    view_area: Rect,
    // of the last layout, see `App::prepare_render`
    screen_width: u16,
    pending_clear: PendingClear,
    // the graph images of the last frame, see `App::draw`
    images: crate::protocol::DrawnImages,
}

// A key kept while what it acts on loads in the background, rather than waiting for it with the
// screen frozen, see `App::must_wait`: as the event it is, typed into a search or a message, or
// pressed after one kept, to follow it.
#[derive(Debug)]
enum Kept {
    Event(UserEvent, KeyEvent),
    Typed(KeyEvent),
    Key(KeyEvent),
    // text pasted, typed once the keys before it ran, see `App::paste`
    Paste(String),
}

// What the left button pressed is on, until it is released.
#[derive(Debug, Clone, Copy)]
enum Press {
    // a border, not dragged yet: released there, it was a click focusing its panel
    Border(Cell),
    // a scrollbar's thumb, dragged, see `App::drag_thumb`
    Thumb(ThumbDrag),
    // the rows of a panel, picked as the pointer moves over them, see `App::handle_gesture`
    Rows(Target),
    // the text of the commit message, selected up to the pointer, see `App::drag_message`
    Message,
}

// A scrollbar's thumb being dragged from the line `from`, its panel showing from `shown` since.
#[derive(Debug, Clone, Copy)]
struct ThumbDrag {
    thumb: Thumb,
    from: u16,
    shown: usize,
}

// The parts of the app that don't depend on the loaded repository, kept when it is reloaded:
// the sidebar, the focus, the pages not shown, the popup and the status line.
#[derive(Debug)]
pub struct AppShell {
    // the refs on the left, beside the graph
    sidebar: RefListState,
    sidebar_mode: SidebarMode,
    // the local changes page while the graph is shown, to come back to it as it was
    parked_local_changes: Option<LocalChangesSnapshot>,
    // the tab of the commit details while the local changes page is shown, to reopen them with
    // their searches and filters
    parked_details: Option<(DetailTab, DetailQueries)>,
    // how the commit details showed their files, for when they open again
    detail_tree_views: TreeViews,
    // the popup confirming a git command, over any view
    dialog: Option<Popup>,
    // what the last frame showed, None before the first
    last_frame: Option<FrameLayout>,
    app_status: AppStatus,
    // the refs, HEAD and the operation in progress as loaded, see `git::refs_snapshot`, so the app's own changes are not
    // taken for outside ones
    refs_snapshot: Option<String>,
    // the history the graph shows
    graph_filter: GraphFilter,
    // the keys of the focused panel shown in a popup, see `UserEvent::KeysToggle`
    keys_popup: bool,
    // the help or the command log, over the page and the sidebar
    overlay: Option<Overlay>,
    // errors and warnings at the top right, until dismissed
    notices: Vec<Notice>,
    // the merge commits folded in the graph, see `UserEvent::NavigateLeft`
    folded_merges: FxHashSet<CommitHash>,
    // a check of the refs or the files came while reloading was paused, see `handle_event`
    missed_check: bool,
    reload: Option<PendingReload>,
    // counts the reloads asked for after the load at the start, see `PendingReload`
    reload_generation: u64,
    // the blame or timeline opening, see `App::open_window`
    opening: Option<Opening>,
    // when the layout of the graph running after folding merges started, see `App::start_regraph`
    regraph: Option<PendingRegraph>,
    // the commit to select once the graph laid out with merges unfolded to show it lands, see
    // `App::reveal_sidebar_selection`, or once it is loaded, see `App::loads_older_commits`
    reveal: Option<CommitHash>,
    // what the mouse does, from its events, see `Pointer`
    pointer: Pointer,
    // what the left button pressed is on
    press: Option<Press>,
    // the actions a right click shows, over everything but the notices
    menu: Option<ActionMenu>,
}

// What the app shows again once the repository reloaded in the background lands.
#[derive(Debug)]
enum Restore {
    // what it shows then, moving meanwhile kept; else what it showed when asked, when what it
    // shows then can't be reloaded, like the help
    Current(Box<RefreshViewContext>),
    // what a command asked for, like the commit it rewrote selected
    Given(Box<RefreshViewContext>),
}

// The repository loaded again in the background, with its graph laid out there too.
#[derive(Debug)]
pub struct Reloaded {
    loaded: Loaded,
    layout: GraphLayout,
}

// Why loading the repository again failed, with its refs as they are now, else the change that
// made it fail would reload again and again, see `App::land_reload`.
#[derive(Debug)]
pub struct ReloadFailed {
    error: String,
    refs_snapshot: Option<String>,
}

// A window over everything opening once its file's last commit is loaded on another thread, see
// `App::open_window`; the rest of the file's history is walked meanwhile, see `FileHistory`.
#[derive(Debug)]
struct Opening {
    window: OpeningWindow,
    // the file, named in the status bar while it loads, see `App::background_activity`
    path: String,
    // redraws the spinner meanwhile
    _spinning: std::sync::mpsc::Sender<()>,
}

#[derive(Debug)]
enum OpeningWindow {
    Blame {
        job: Job<FileBlameResult>,
        history: Job<FileHistoryResult>,
        line: Option<usize>,
    },
    Timeline {
        job: Job<Result<FileRevision, String>>,
        history: Job<FileHistoryResult>,
    },
}

impl Opening {
    // What the status bar says once it takes long, see `shows_loading`.
    fn activity(&self) -> Option<String> {
        let (name, started) = match &self.window {
            OpeningWindow::Blame { job, .. } => ("blame", job.started()),
            OpeningWindow::Timeline { job, .. } => ("timeline", job.started()),
        };
        shows_loading(started).then(|| format!("Loading the {name} of {}", self.path))
    }
}

// The layout of the graph running in the background after folding merges, see
// `App::start_regraph`.
#[derive(Debug)]
struct PendingRegraph {
    started: Instant,
    // stops it once another replaces it
    cancel: Cancel,
}

// The reload of the repository running in the background, see `App::start_reload`.
#[derive(Debug)]
struct PendingReload {
    // of the first one asked for while the others ran, see `App::background_activity`
    started: Instant,
    // of the latest one asked for: a result of one asked for before is dropped
    generation: u64,
    restore: Restore,
    // stops the latest one once another is asked for
    cancel: Cancel,
}

// What covers the page and the sidebar, taking the keys: the keys of the whole app (see
// `UserEvent::HelpToggle`), the blame or the timeline of a file, or the git commands run (see
// `UserEvent::CommandLog`), over everything.
#[derive(Debug)]
enum Overlay {
    Help(HelpView),
    File(FileWindow),
    CommandLog(CommandLogState),
}

impl Overlay {
    // Its name in the page bar, with the path of the file of the blame and the timeline.
    fn title(&self) -> (&'static str, Option<&str>) {
        match self {
            Overlay::Help(_) => ("Keys", None),
            Overlay::File(FileWindow::Blame(blame)) => ("Blame", Some(blame.path())),
            Overlay::File(FileWindow::Timeline(timeline)) => ("Timeline", Some(timeline.path())),
            Overlay::CommandLog(_) => ("Command Log", None),
        }
    }
}

// The blame or the timeline of a file, see `UserEvent::Blame` and `UserEvent::Timeline`.
#[derive(Debug)]
enum FileWindow {
    Blame(Box<BlameView>),
    Timeline(Box<TimelineView>),
}

// Calls the same method on whichever window is open, like `on_page!`.
macro_rules! on_window {
    ($window:expr_2021, $w:ident => $call:expr_2021) => {
        match $window {
            FileWindow::Blame($w) => $call,
            FileWindow::Timeline($w) => $call,
        }
    };
}

// What the window loads in the background for its keys.
impl Loads for FileWindow {
    fn acts_on_loading(&self, event: UserEvent) -> bool {
        on_window!(self, w => w.acts_on_loading(event))
    }

    fn load_for(&mut self, event: UserEvent) {
        on_window!(self, w => w.load_for(event))
    }
}

impl FileWindow {
    // Loads what it shows again, once the diffs are shown otherwise.
    fn reload(&mut self, repository: &Repository) {
        match self {
            FileWindow::Blame(blame) => blame.reload(),
            FileWindow::Timeline(timeline) => timeline.reload_diff(repository),
        }
    }

    // While a search is typed, keys go to it as they are.
    fn is_typing(&self) -> bool {
        on_window!(self, w => w.is_typing())
    }

    fn handle_event(&mut self, event: UserEvent, key: KeyEvent, repository: &Repository) {
        on_window!(self, w => w.handle_event(event, key, repository))
    }

    fn clear_picks_off(&mut self, target: Option<Target>) {
        on_window!(self, w => w.clear_picks_off(target))
    }

    // See `View::point`.
    fn point(&mut self, target: Target, row: Option<usize>, picks: OnPicks) -> bool {
        on_window!(self, w => w.point(target, row, picks))
    }

    fn is_visual(&self) -> bool {
        on_window!(self, w => w.is_visual())
    }

    // The lines of the blame and the diff of the timeline have keys of their own, like y copying
    // the selected lines.
    fn scope(&self) -> Scope {
        let pane = match self {
            FileWindow::Blame(blame) => blame.is_text_focused(),
            FileWindow::Timeline(timeline) => timeline.is_diff_focused(),
        };
        if pane {
            Scope::FileHistoryPane
        } else {
            Scope::FileHistory
        }
    }

    fn keys(&self) -> KeyList {
        on_window!(self, w => w.keys())
    }

    // See `View::resizable_panel`.
    fn resizable_panel(&self, size: Size) -> Option<Panel> {
        match (self, size) {
            (FileWindow::Blame(_), Size::Width) => Some(Panel::BlameCommits),
            (FileWindow::Timeline(_), Size::Width) => Some(Panel::TimelineCommits),
            (_, Size::Height) => None,
        }
    }

    fn move_focus(&mut self, direction: Direction) {
        on_window!(self, w => w.move_focus(direction))
    }

    fn render(&mut self, f: &mut Frame, area: Rect) {
        on_window!(self, w => w.render(f, area))
    }

    // Before drawing: what loads in the background, once loaded: the blame of another commit,
    // the diff of the timeline.
    fn update(&mut self, repository: &Repository) {
        on_window!(self, w => w.poll_loading(repository))
    }
}

// A popup confirming a git command; `reveal` is when it shows, while it waits for the key opening
// it to be pressed again, which runs the command right away, see `QUICK_RUN_DELAY`.
#[derive(Debug)]
struct Popup {
    dialog: GitDialog,
    reveal: Option<Instant>,
}

// Whether diffing `compare` is diffing with the current branch, whose commits the graph then dims
// off it like everywhere; two other refs are shown alike.
fn compare_with_head(compare: &Compare, repository: &Repository) -> bool {
    let branch = repository.current_branch();
    let is_head = |rev: &Rev| match rev {
        Rev::Head => true,
        Rev::Ref(NamedRef::Branch(name)) => branch.as_deref() == Some(name),
        Rev::Commit(_) | Rev::Ref(_) => false,
    };
    is_head(&compare.base) || is_head(&compare.target)
}

// The history the graph shows, its commits only are loaded.
#[derive(Debug, Default, Clone)]
enum GraphFilter {
    #[default]
    All,
    // a branch's or a remote branch's, the current branch's for None, see `UserEvent::ActiveBranchOnly`
    BranchOnly(Option<NamedRef>),
    // that of two refs diffed from the sidebar while their comparison is shown, going back to
    // `before` once it isn't, see `end_stale_ref_compare`
    Compare {
        refs: Compare,
        before: Box<GraphFilter>,
    },
}

impl AppShell {
    fn sidebar_focused(&self) -> bool {
        self.sidebar_mode == SidebarMode::Focused
    }

    // The revisions whose history the graph shows, None for all.
    pub fn graph_revisions(&self) -> Option<Vec<String>> {
        match &self.graph_filter {
            GraphFilter::All => None,
            GraphFilter::BranchOnly(None) => Some(vec!["HEAD".into()]),
            // not a tag of the same name
            GraphFilter::BranchOnly(Some(branch)) => Some(vec![branch.full_name()]),
            GraphFilter::Compare { refs, .. } => {
                Some(vec![refs.base.git_name(), refs.target.git_name()])
            }
        }
    }

    // What the graph shows, when not all of the history, for the title of the commit list.
    fn graph_filter_note(&self, repository: &Repository) -> Option<FilterNote> {
        match &self.graph_filter {
            GraphFilter::All => None,
            GraphFilter::BranchOnly(branch) => Some(FilterNote::BranchOnly(format!(
                "{} only",
                branch
                    .as_ref()
                    .map(|branch| branch.name().to_string())
                    .or_else(|| repository.current_branch())
                    .unwrap_or_else(|| "HEAD".into())
            ))),
            GraphFilter::Compare { refs, .. } => Some(FilterNote::Compare(format!(
                "{} ↔ {}",
                refs.base.shown(),
                refs.target.shown()
            ))),
        }
    }

    pub fn reset_graph_filter(&mut self) {
        self.graph_filter = GraphFilter::All;
    }
}

#[derive(Debug)]
pub struct App<'a> {
    // shared with the threads laying its graph out again, see `AppEvent::FoldMerge`
    repository: &'a Arc<Repository>,
    // how to load it again
    load_options: LoadOptions,
    view: View<'a>,
    shell: AppShell,
    ctx: Rc<AppContext>,
    ec: &'a EventController,
}

impl<'a> App<'a> {
    pub fn new(
        repository: &'a Arc<Repository>,
        load_options: LoadOptions,
        graph_image_manager: GraphImageManager<'a>,
        launch: Launch,
        ctx: Rc<AppContext>,
        ec: &'a EventController,
        before: Before,
    ) -> Self {
        // what the app before the reload drew is not what this one shows
        ctx.layout.borrow_mut().clear_hits();
        let (shell, refresh_view_context, whole) = match before {
            Before::App(shell, context) => (Some(*shell), Some(*context), None),
            Before::Start(whole) => (None, None, whole),
        };
        let graph = graph_image_manager.graph();
        // kept past the move of the manager into the commit list below; with the newest commits only,
        // the primary branch may be on an older one, still loading
        let warning = (graph.warning.clone()).filter(|_| !repository.is_newest_only());
        // diffing a ref from the sidebar, the commits off the current branch are dimmed as
        // everywhere when one of the two is it, else both are shown alike
        let dimming = match shell.as_ref().map(|s| &s.graph_filter) {
            Some(GraphFilter::Compare { refs, .. }) if !compare_with_head(refs, repository) => {
                Dimming::None
            }
            _ => Dimming::OffHead,
        };
        let mut commit_list_state = CommitListState::new(
            repository,
            graph_image_manager,
            dimming,
            ctx.search_options.clone(),
            ctx.ui_config.common.scrolloff as usize,
        );
        // the checked-out branch, or the detached HEAD, marked in the graph and the sidebar
        commit_list_state.set_head(repository.head().clone());
        commit_list_state.set_filter_note(
            shell
                .as_ref()
                .and_then(|shell| shell.graph_filter_note(repository)),
        );
        if let InitialSelection::Head = launch.selection {
            match repository.head() {
                Head::Branch { name, .. } => {
                    commit_list_state.select_ref(&NamedRef::Branch(name.clone()).full_name())
                }
                Head::Detached { target } => {
                    commit_list_state.select_commit_hash(target);
                }
                Head::Unborn { .. } | Head::None => {}
            }
        }
        let view = View::of_list(commit_list_state, repository, ctx.clone(), ec.sender());

        set_short_hash_len(repository);
        if shell.is_none() {
            // git stages no hunk without a line around it, see `AppContext::adjust_diff_context`
            let mut options = ctx.diff_options.get();
            options.context = repository
                .config_number("diff.context")
                .map_or(options.context, |lines| lines.max(1));
            ctx.diff_options.set(options);
        }
        let refs = repository.all_refs();
        let loaded_refs = repository.refs_snapshot().map(String::from);
        let mut shell = match shell {
            Some(mut shell) => {
                shell.sidebar.set_refs(
                    &refs,
                    repository.remotes(),
                    repository.ref_order(),
                    repository.head(),
                );
                shell.refs_snapshot = loaded_refs;
                shell
            }
            None => AppShell {
                sidebar: {
                    let mut sidebar =
                        RefListState::new(&refs, repository.remotes(), repository.ref_order());
                    sidebar.set_head(repository.head());
                    sidebar
                },
                sidebar_mode: SidebarMode::Shown,
                parked_local_changes: ctx
                    .state_dir
                    .as_ref()
                    .and_then(|dir| kept_message::read(dir, repository.path()))
                    .map(|message| LocalChangesSnapshot::with_message(&message)),
                parked_details: None,
                detail_tree_views: TreeViews {
                    changes: TreeView::Tree,
                    files: TreeView::Tree,
                },
                dialog: None,
                last_frame: None,
                app_status: AppStatus::default(),
                refs_snapshot: loaded_refs,
                graph_filter: GraphFilter::All,
                keys_popup: false,
                overlay: None,
                notices: Vec::new(),
                folded_merges: FxHashSet::default(),
                missed_check: false,
                reload: None,
                reload_generation: 0,
                opening: None,
                regraph: None,
                reveal: None,
                pointer: Pointer::default(),
                press: None,
                menu: None,
            },
        };
        // gone, like after a rebase
        shell
            .folded_merges
            .retain(|h| repository.commit(h).is_some());
        shell
            .sidebar
            .set_branches(repository.local_branches().clone());

        let mut app = Self {
            repository,
            load_options,
            view,
            shell,
            ctx,
            ec,
        };

        if let Some(warning) = &warning {
            app.notify(Notice::warning, warning.clone());
        }
        if let Some(err) = repository.local_changes_error() {
            app.notify(Notice::error, err.to_string());
        }

        match refresh_view_context {
            Some(context) => app.init_with_context(context),
            None => {
                if launch.page == StartPage::LocalChanges {
                    app.show_local_changes_page();
                }
                if launch.fetch && !repository.remotes().is_empty() {
                    app.fetch_on_launch();
                }
                let context = app.view.refresh_context();
                if let Some((WholeLoad { started, cancel }, context)) = whole.zip(context) {
                    app.shell.reload = Some(PendingReload {
                        started,
                        generation: app.shell.reload_generation,
                        restore: Restore::Current(Box::new(context)),
                        cancel,
                    });
                    // checked out on an older commit, selected once it is loaded
                    if let InitialSelection::Head = launch.selection {
                        let head = repository.head_commit();
                        app.shell.reveal = head.filter(|head| repository.commit(head).is_none());
                    }
                }
            }
        }
        app.end_stale_ref_compare();
        app.regraph_if_stale();

        app
    }

    // Takes the page out, leaving none until the next one, built on its commit list, replaces it.
    fn take_list_state(&mut self) -> Option<CommitListState<'a>> {
        if let View::Detail(view) = &self.view {
            self.shell.detail_tree_views = view.tree_views();
        }
        std::mem::take(&mut self.view).into_list_state()
    }

    // Shows `view` in place of the page; once the comparison of refs diffed from the sidebar is
    // closed, the graph shows the history it showed before again.
    fn replace_view(&mut self, view: View<'a>) {
        self.view = view;
        // a click acts on what was drawn, not on the rows of the new view in its place
        self.ctx.layout.borrow_mut().clear_hits();
        self.end_stale_ref_compare();
    }

    // The graph shows the history of the refs diffed from the sidebar only while their comparison
    // is shown: once it closed, or wasn't opened again after a reload (a ref gone, another page
    // shown), the graph shows the history it showed before.
    fn end_stale_ref_compare(&mut self) {
        let comparing = matches!(&self.view, View::Detail(view) if view.is_comparing());
        if let (GraphFilter::Compare { before, .. }, false) = (&self.shell.graph_filter, comparing)
        {
            self.shell.graph_filter = (**before).clone();
            self.view.refresh();
        }
    }
}

impl App<'_> {
    // Keeps the message typed and not committed, and how often each action ran, for the next start,
    // as the app quits.
    pub fn keep_state(&self) -> io::Result<()> {
        let Some(state_dir) = &self.ctx.state_dir else {
            return Ok(());
        };
        let snapshot = match &self.view {
            View::LocalChanges(view) => Some(view.context()),
            _ => self.shell.parked_local_changes.clone(),
        };
        let message = snapshot.and_then(|page| page.commit_draft.typed_message());
        kept_message::keep(state_dir, self.repository.path(), message.as_deref())?;
        self.ctx.usage.borrow().keep(state_dir)
    }

    // What is kept of the app when the repository is reloaded.
    pub fn into_shell(self) -> AppShell {
        self.shell
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<Ret, std::io::Error> {
        loop {
            self.prepare_render(terminal.size()?.into());
            let now = self.ctx.now;
            let drawn = now();
            // Keep image deletion, uploads, and text updates in the same frame.
            // Preparation and event handling stay outside the synchronized update.
            io::stdout().sync_update(|_| self.draw(terminal))??;
            let event = match self.next_wake(drawn) {
                Some(at) => match self.ec.recv_timeout(at.saturating_duration_since(now())) {
                    Some(event) => event,
                    None => {
                        self.expire(now());
                        continue;
                    }
                },
                None => self.ec.recv(),
            };
            // handles it and what came meanwhile, like the repeats of a held key, before drawing
            // again, so the screen keeps up; what the views load for a selection waits for the draw
            let started = Instant::now();
            let mut next = Some(event);
            while let Some(event) = next {
                if let Some(ret) = self.handle_event(event) {
                    return Ok(ret);
                }
                next = (started.elapsed() < MAX_BATCH)
                    .then(|| self.ec.try_recv())
                    .flatten();
            }
        }
    }

    // When the app wakes up without an event, after the frame drawn at `drawn`: to show the popup
    // waiting for a second press, to drop expired notices, to say what runs long loads, or to
    // start the search once typing settled.
    fn next_wake(&self, drawn: Instant) -> Option<Instant> {
        let expiry = self.shell.notices.iter().map(|n| n.until).min();
        let reveal = self.shell.dialog.as_ref().and_then(|popup| popup.reveal);
        let shown = background::next_shown(drawn);
        let search = self.view.settles_at();
        [expiry, reveal, shown, search].into_iter().flatten().min()
    }

    // Handles one event; returns what ends the app or reloads it. A check of the refs or the files
    // skipped meanwhile, while reloading was paused, is made again once it isn't, so the repository
    // as loaded keeps up as well as it can.
    fn handle_event(&mut self, event: AppEvent) -> Option<Ret> {
        let ret = self.handle(event);
        if self.shell.missed_check && !self.refresh_paused() {
            self.shell.missed_check = false;
            self.ec.refresh_now();
        }
        ret
    }

    fn handle(&mut self, event: AppEvent) -> Option<Ret> {
        // what may change what is shown, like a key: a click before the next frame acts on nothing
        // rather than on a row that moved; the ticks and checks coming while git runs or every few
        // seconds change nothing until then, but files reloaded in place, see `reload_files`
        let unchanged = matches!(
            event,
            AppEvent::Mouse(_)
                | AppEvent::SpinnerTick
                | AppEvent::Loaded
                | AppEvent::RefsSnapshot(..)
                | AppEvent::FilesTick(..)
                | AppEvent::FocusGained
                | AppEvent::LocalChangesChanged
        );
        if !unchanged {
            self.ctx.layout.borrow_mut().clear_hits();
        }
        match event {
            AppEvent::Key(key) if !self.shell.app_status.kept.is_empty() => {
                if !self.force_quit(&key) {
                    self.keep_after(key);
                }
            }
            AppEvent::Key(key) => self.handle_key(key),
            AppEvent::Mouse(mouse) => self.handle_mouse(mouse),
            AppEvent::Quit => {
                // quitting would kill the git commands half done (a stash never popped), so it
                // waits for them; asking again quits right away
                let mut running = self.ctx.running_tasks.borrow_mut();
                if !running.is_empty() && !running.quit_after {
                    running.quit_after = true;
                    let names: Vec<_> = running.iter().map(|r| r.task.running.as_str()).collect();
                    let finish = if names.len() > 1 {
                        "finish"
                    } else {
                        "finishes"
                    };
                    self.ec.send(AppEvent::NotifyWarn(format!(
                        "Quitting once {} {finish}, quit again to quit now",
                        names.join(" and ")
                    )));
                    return None;
                }
                drop(running);
                return Some(Ret::Quit);
            }
            AppEvent::Paste(text) => self.paste(&text),
            AppEvent::OpenDetail(tab) => {
                self.open_detail(tab);
            }
            AppEvent::CloseDetail => {
                if let View::Detail(_) = self.view {
                    self.show_list();
                }
            }
            AppEvent::ShowAllCommits => {
                self.shell.graph_filter = GraphFilter::All;
                self.view.refresh();
            }
            AppEvent::RunExternal(command) => {
                self.run_external(&command);
            }
            AppEvent::StartTask(task) => self.start_task(task),
            AppEvent::TaskFinished {
                id,
                result,
                refusal,
            } => {
                if self.finish_task(id, result, refusal) {
                    self.ec.send(AppEvent::Quit);
                }
            }
            // what changed meanwhile, without reloading everything when nothing did, loaded in the
            // background
            AppEvent::LocalChangesChanged | AppEvent::FocusGained => self.ec.refresh_now(),
            AppEvent::FilesTick(files, _) if !self.refresh_paused() => self.reload_files(files),
            AppEvent::RefsSnapshot(snapshot, _) if !self.refresh_paused() => {
                self.check_refs(snapshot);
            }
            // checked again once reloading isn't paused, see `handle_event`
            AppEvent::FilesTick(..) | AppEvent::RefsSnapshot(..) => self.shell.missed_check = true,
            // only redraws
            AppEvent::SpinnerTick | AppEvent::Resize | AppEvent::Loaded => {}
            AppEvent::OpenHelp => {
                let here = self.focused_keys();
                let scope = self.current_scope();
                let help = HelpView::new(self.ctx.clone(), self.ec.sender(), &here, scope);
                self.shell.overlay = Some(Overlay::Help(help));
            }
            AppEvent::RunAction(event) => {
                self.shell.overlay = None;
                self.clear_status_line();
                self.dispatch(event, KeyEvent::new(KeyCode::Null, KeyModifiers::NONE));
            }
            AppEvent::CloseOverlay => {
                self.shell.overlay = None;
            }
            // blaming takes long in a big repository, and walking the file's history longer: the
            // window opens once the blame, or the commit to show, is loaded on another thread, see
            // `open_window`
            AppEvent::OpenBlame { commit, path, line } => {
                let work = self.repository.file_blame_work(
                    &commit,
                    &path,
                    self.ctx.diff_options.get().whitespace,
                );
                let job = Job::read(self.ec.sender(), work);
                let work = self.repository.file_history_work(&commit, &path);
                let history = Job::read(self.ec.sender(), work);
                self.start_opening(OpeningWindow::Blame { job, history, line }, path);
            }
            AppEvent::OpenTimeline { commit, path } => {
                let work = self.repository.last_revision_work(&commit, &path);
                let job = Job::read(self.ec.sender(), work);
                let work = self.repository.file_history_work(&commit, &path);
                let history = Job::read(self.ec.sender(), work);
                self.start_opening(OpeningWindow::Timeline { job, history }, path);
            }
            AppEvent::Checkout(commit) => {
                let command = graph_command(self.repository, UserEvent::Checkout, commit, vec![]);
                self.run_graph_command(command);
            }
            AppEvent::ShowCommit(commit) => self.show_commit(&commit),
            AppEvent::OpenDialog(dialog) => self.open_dialog(Ok(*dialog)),
            AppEvent::CopyToClipboard { name, value } => {
                self.copy_to_clipboard(name, value);
            }
            AppEvent::CopyHashes { commits, form } => {
                let hashes = match form {
                    CopyForm::Short => self.repository.short_hashes(&commits),
                    CopyForm::Full => commits.iter().map(|c| c.as_str().into()).collect(),
                };
                let name = match (form, &commits[..]) {
                    (CopyForm::Short, [_]) => "Commit SHA (short)",
                    (CopyForm::Short, _) => "Commit SHAs (short)",
                    (CopyForm::Full, [_]) => "Commit SHA",
                    (CopyForm::Full, _) => "Commit SHAs",
                };
                self.copy_to_clipboard(name.into(), hashes.join("\n"));
            }
            AppEvent::Link { target, action } => self.open_link(&target, action),
            AppEvent::Links { targets, action } => self.handle_links(&targets, action),
            AppEvent::OpenUrl { url, action } => self.open_url(url, action),
            AppEvent::Reload => {
                if let Some(context) = self.view.refresh_context() {
                    self.start_reload(Restore::Current(Box::new(context)));
                }
            }
            AppEvent::Refresh(context) => self.start_reload(Restore::Given(Box::new(context))),
            AppEvent::Reloaded { generation, result } => {
                return self.land_reload(generation, result);
            }
            AppEvent::FoldMerge { commit, fold } => {
                match fold {
                    Fold::Folded => self.shell.folded_merges.insert(commit),
                    Fold::Unfolded => self.shell.folded_merges.remove(&commit),
                };
                self.regraph_if_stale();
            }
            AppEvent::Regraphed { from, layout } => {
                // laid out before the repository was loaded again, of commits it may no longer
                // have, or before merges were folded since: one laid out since replaces it, see
                // `regraph_if_stale`. Its repository may be the last of the one before, freed
                // elsewhere.
                if !Arc::ptr_eq(&from, self.repository) || layout.folded != self.shell.folded_merges
                {
                    drop_elsewhere((from, layout));
                    return None;
                }
                self.shell.regraph = None;
                let context = self.view.refresh_context();
                if let Some(mut context) = context {
                    if let Some(commit) = self.shell.reveal.take() {
                        context.list_context_mut().select = Reselect::Commit(commit);
                    }
                    // drawn over the last frame: only the rows that changed are drawn again
                    let images = self
                        .take_list_state()
                        .map(CommitListState::into_graph_images);
                    let context = Box::new(context);
                    return Some(Ret::Regraph {
                        context,
                        layout,
                        images,
                    });
                }
            }
            AppEvent::ClearStatusLine => {
                self.clear_status_line();
            }
            AppEvent::UpdateStatusInput {
                message,
                cursor_byte_index,
                outcome,
            } => {
                self.shell.app_status.status_line = StatusLine::Input {
                    message,
                    cursor_byte_index,
                    outcome,
                };
            }
            AppEvent::UpdateSearchResult { outcome, options } => {
                self.shell.app_status.status_line = StatusLine::SearchResult { outcome, options };
            }
            AppEvent::NotifySuccess(msg) => {
                self.shell.app_status.status_line = StatusLine::NotificationSuccess(msg);
            }
            AppEvent::NotifyWarn(msg) => {
                self.notify(Notice::warning, msg);
            }
            AppEvent::NotifyError(msg) => {
                self.notify(Notice::error, msg);
            }
        }
        None
    }

    // Types pasted text where keys are typed, as if pressed one at a time; elsewhere it is no keys,
    // which could run anything. A newline or a tab would finish typing or switch fields, so it is
    // a space, but in the commit message, where it is the new line or the tab itself. After keys
    // kept, or a key of it kept, what is left of it is kept whole to follow them, see `Kept`.
    fn paste(&mut self, text: &str) {
        if !self.shell.app_status.kept.is_empty() {
            self.shell
                .app_status
                .kept
                .push_back(Kept::Paste(text.into()));
            return;
        }
        // a popup's keys would run it, see `is_typing`, which covers its text field and filter
        if !self.is_typing() {
            return;
        }
        let message = self.view.is_typing_message();
        // terminals send a newline as \r, some as \r\n
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let count = text.chars().count();
        for (i, (at, c)) in text.char_indices().enumerate() {
            if !self.shell.app_status.kept.is_empty() {
                self.shell
                    .app_status
                    .kept
                    .push_back(Kept::Paste(text[at..].into()));
                break;
            }
            let code = match c {
                '\n' if message => KeyCode::Enter,
                '\n' | '\t' if !message => KeyCode::Char(' '),
                c => KeyCode::Char(c),
            };
            self.ctx.pasting.set(i + 1 < count);
            // typed, a key ends or reloads nothing
            self.handle(AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
            self.ctx.pasting.set(false);
        }
    }

    // Lays the page out in the screen's `area` before handling the next events and drawing; the
    // keys kept run once what they act on is loaded, see `Kept`.
    fn prepare_render(&mut self, area: Rect) {
        self.shell.app_status.screen_width = area.width;
        // the panel filling the window does until the focus leaves it
        if !self.is_zoomed() {
            self.ctx.layout.borrow_mut().zoomed = None;
        }
        let [_, view_area, _] = split_app_areas(area);
        let [sidebar_area, view_area] = self.split_sidebar(view_area);
        let scrolloff = self.ctx.ui_config.common.scrolloff as usize;
        self.shell.sidebar.fit(sidebar_area, scrolloff);
        self.shell.app_status.view_area = view_area;
        self.view.update_layout(view_area);
        self.view.prepare_graph_uploads();
        self.open_window();
        if let Some(popup) = self.shell.dialog.as_mut() {
            let path = self.repository.path();
            popup.dialog.look_up(path, || self.ec.sender());
        }
        // the keys pressed before the conflicts showed don't confirm past them
        let warned = self
            .shell
            .dialog
            .as_mut()
            .is_some_and(|popup| popup.dialog.poll_conflicts());
        if warned {
            self.shell.app_status.kept.clear();
        }
        if let Some(Overlay::File(window)) = &mut self.shell.overlay {
            window.update(self.repository);
        }
        // the keys kept, once what they act on is loaded, laid out again after them
        if self.run_kept() {
            self.prepare_render(area);
        }
    }

    // The blame or timeline of `path` loading, a spinner going meanwhile, see `open_window`.
    fn start_opening(&mut self, window: OpeningWindow, path: String) {
        let _spinning = spin(self.ec.sender());
        self.shell.opening = Some(Opening {
            window,
            path,
            _spinning,
        });
    }

    // Opens the blame or timeline once what it opens on is loaded, see `AppEvent::OpenBlame`.
    fn open_window(&mut self) {
        let (ctx, tx) = (self.ctx.clone(), self.ec.sender());
        let Some(opening) = self.shell.opening.take() else {
            return;
        };
        let window = match opening.window {
            OpeningWindow::Blame { job, history, line } => match job.try_take() {
                None => {
                    let window = OpeningWindow::Blame { job, history, line };
                    self.shell.opening = Some(Opening { window, ..opening });
                    return;
                }
                Some(loaded) => loaded.map(|(revision, blame)| {
                    let history = FileHistory::of(revision, history);
                    let view = BlameView::of(history, blame, line, ctx, tx);
                    FileWindow::Blame(Box::new(view))
                }),
            },
            OpeningWindow::Timeline { job, history } => match job.try_take() {
                None => {
                    let window = OpeningWindow::Timeline { job, history };
                    self.shell.opening = Some(Opening { window, ..opening });
                    return;
                }
                Some(loaded) => loaded.map(|revision| {
                    let mut view = TimelineView::of(FileHistory::of(revision, history), ctx, tx);
                    view.show_selected(self.repository);
                    FileWindow::Timeline(Box::new(view))
                }),
            },
        };
        match window {
            Ok(window) => self.shell.overlay = Some(Overlay::File(window)),
            Err(err) => self.ec.send(AppEvent::NotifyError(err)),
        }
    }

    // Whether what is shown loads in the background, see `Job`.
    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        let window = match &self.shell.overlay {
            Some(Overlay::File(FileWindow::Timeline(timeline))) => timeline.is_loading(),
            Some(Overlay::File(FileWindow::Blame(blame))) => blame.is_loading(),
            _ => false,
        };
        let shell = &self.shell;
        let checking = shell
            .dialog
            .as_ref()
            .is_some_and(|p| p.dialog.is_checking_conflicts() || p.dialog.is_looking_up());
        window
            || checking
            || shell.opening.is_some()
            || shell.regraph.is_some()
            || self.view.is_loading()
    }

    fn draw(&mut self, terminal: &mut DefaultTerminal) -> Result<(), std::io::Error> {
        let keys = self.keys_popup_keys();
        let clear = self.frame_clear();
        match clear {
            PendingClear::None => {}
            PendingClear::ViewImages => self.clear_view_image_area(terminal)?,
            PendingClear::Screen => {
                self.ctx.image_protocol.clear();
                repaint_fullscreen(terminal);
            }
        }
        self.flush_pending_graph_uploads()?;
        let images = std::mem::take(&mut self.shell.app_status.images);
        terminal.draw(|f| self.render(f, &keys))?;
        // a graph image covered, like by a popup or the help, uncovered or gone: the terminal would
        // keep showing what isn't drawn again, so the frame is drawn again on a cleared screen
        let now = &self.shell.app_status.images;
        if clear != PendingClear::Screen && self.ctx.image_protocol.needs_redraw(&images, now) {
            self.ctx.image_protocol.clear();
            repaint_fullscreen(terminal);
            terminal.draw(|f| self.render(f, &keys))?;
        }
        Ok(())
    }

    // The keys of what has the focus: the popup, the sidebar or the view.
    fn local_hints(&self) -> Vec<KeyHint> {
        if let Some(dialog) = self.visible_dialog() {
            dialog.keys(self.ctx.search_options.get()).hints()
        } else if self.shell.menu.is_some() {
            ActionMenu::keys().hints()
        } else if let Some(mut keys) = self.overlay_keys() {
            // and the keys of the app working over it
            keys.extend(self.app_keys());
            keys.hints()
        } else {
            self.panel_keys().hints()
        }
    }

    // The keys working where the focus is: the window's, the sidebar's or the page's, then the
    // app's, the most useful first for the keys list.
    fn focused_keys(&self) -> KeyList {
        if let Some(Popup { dialog, .. }) = &self.shell.dialog {
            return dialog.keys(self.ctx.search_options.get());
        }
        if self.shell.menu.is_some() {
            return ActionMenu::keys();
        }
        let mut keys = self.panel_keys();
        keys.extend(self.app_keys());
        keys
    }

    // The keys of the window over the page, the sidebar or the page, where the focus is.
    fn panel_keys(&self) -> KeyList {
        match self.overlay_keys() {
            Some(overlay) => overlay,
            None => {
                let keys = match self.shell.sidebar_focused() {
                    true => self.sidebar_keys(),
                    false => self.view.keys(),
                };
                // esc shows all the panels again first
                match self.is_zoomed() {
                    true => keys.without(UserEvent::Cancel),
                    false => keys,
                }
            }
        }
    }

    // The keys finishing the sequence started, which work where the focus is, and what they do.
    fn next_keys(&self) -> Vec<KeyLabel> {
        let keys = self.focused_keys();
        self.ctx
            .keybind
            .continuations(self.current_scope(), &self.shell.app_status.pending_keys)
            .into_iter()
            .filter_map(|(next, event)| Some(KeyLabel::new(next, keys.describe(event)?)))
            .collect()
    }

    // The keys and what they do, without those bound to no key.
    fn shown_keys(&self, hints: Vec<KeyHint>) -> Vec<KeyLabel> {
        // named as they are bound where the focus is
        let scope = self.current_scope();
        hints
            .into_iter()
            .map(|(events, action)| KeyLabel::new(self.ctx.short_keys(scope, &events), action))
            .filter(|label| !label.keys.is_empty())
            .collect()
    }

    // Moves in the command log, scrolls the output of the selected command, copies it, or closes.
    fn handle_command_log_event(&mut self, event: UserEvent) {
        let Some(Overlay::CommandLog(state)) = self.shell.overlay.as_mut() else {
            return;
        };
        match event {
            UserEvent::Cancel | UserEvent::CommandLog => self.shell.overlay = None,
            UserEvent::FocusPanel(n) => state.focus_panel(n),
            event if state.move_selection(event) => {}
            event if state.scroll_output(event) => {}
            UserEvent::ShortCopy | UserEvent::FullCopy => {
                if let Some(text) = state.selected_text() {
                    self.ec.send(AppEvent::copy("Command and output", text));
                }
            }
            _ => {}
        }
    }

    // Whether the keys go to a popup, typed text or the help, which take only their own: then
    // these are in the status bar, else those of the whole app, the others in the keys popup.
    fn keys_are_local(&self) -> bool {
        self.visible_dialog().is_some()
            || self.shell.menu.is_some()
            || self.shell.overlay.is_some()
            || self.is_typing()
    }

    // The keys of the focused panel and what they do, for the keys popup; empty when it is
    // hidden. Computed once a frame, for clearing the screen and drawing.
    fn keys_popup_keys(&self) -> Vec<KeyLabel> {
        // after the first keys of a sequence, the keys finishing it, like which-key
        if !self.shell.app_status.pending_keys.is_empty() {
            return self.next_keys();
        }
        // over the windows with keys of their own, not the help, which lists them all
        let shown = match self.shell.overlay {
            Some(Overlay::File(_) | Overlay::CommandLog(_)) => {
                self.visible_dialog().is_none() && !self.is_typing()
            }
            _ => !self.keys_are_local(),
        };
        if !self.shell.keys_popup || !shown {
            return vec![];
        }
        self.shown_keys(self.local_hints())
    }

    // What to clear before drawing the frame: the graph images stay on the screen until cleared,
    // so they are when the layout changes. Text views cover the area of the images they replace,
    // and the whole screen is cleared when the graph comes back, or moves; what is drawn over the
    // images is seen to in `draw`.
    fn frame_clear(&mut self) -> PendingClear {
        let layout = FrameLayout {
            view: self.view.kind(),
            sidebar_collapsed: self.sidebar_collapsed(),
            panels: self.ctx.layout.borrow().version(),
            zoomed: self.ctx.layout.borrow().zoomed,
        };
        let clear = match self.shell.last_frame.replace(layout) {
            None => PendingClear::Screen,
            // the graph moves
            Some(last)
                if last.sidebar_collapsed != layout.sidebar_collapsed
                    || last.panels != layout.panels
                    || last.zoomed != layout.zoomed =>
            {
                PendingClear::Screen
            }
            Some(last) if last.view == layout.view => PendingClear::None,
            Some(last) if layout.view == ViewKind::List || last.view == ViewKind::LocalChanges => {
                PendingClear::Screen
            }
            Some(_) => PendingClear::ViewImages,
        };
        // a program run in the terminal also needs the screen cleared
        std::mem::take(&mut self.shell.app_status.pending_clear).max(clear)
    }

    fn flush_pending_graph_uploads(&mut self) -> Result<(), std::io::Error> {
        let uploads = self.view.drain_pending_graph_uploads();
        if uploads.is_empty() {
            return Ok(());
        }

        let mut stdout = io::stdout().lock();
        for upload in uploads {
            stdout.write_all(upload.as_bytes())?;
        }
        stdout.flush()
    }

    fn render(&mut self, f: &mut Frame, keys: &[KeyLabel]) {
        let base = Block::default()
            .fg(self.ctx.color_theme.fg)
            .bg(self.ctx.color_theme.bg);
        f.render_widget(base.clone(), f.area());

        let [page_bar_area, app_area, status_line_area] = split_app_areas(f.area());
        // the panels place their borders to drag, and what a click finds, as they are drawn
        {
            let mut layout = self.ctx.layout.borrow_mut();
            layout.clear_borders();
            layout.clear_hits();
        }
        self.render_page_bar(f, page_bar_area);
        let [sidebar_area, view_area] = self.split_sidebar(app_area);
        if self.sidebar_shown() && !self.sidebar_collapsed() && !self.is_zoomed() {
            self.ctx
                .layout
                .borrow_mut()
                .place(Panel::Sidebar, sidebar_area, Edge::Right);
        }

        self.shell.app_status.view_area = view_area;

        // views are replaced while switching pages, they take the focus as they are drawn
        let shown = self.ctx.layout.borrow().zoomed;
        if self.sidebar_shown() && shown.is_none_or(|panel| panel == ZoomPanel::Sidebar) {
            let sidebar = RefList::new(self.ctx.clone(), self.sidebar_mode());
            f.render_stateful_widget(sidebar, sidebar_area, &mut self.shell.sidebar);
        }
        if shown != Some(ZoomPanel::Sidebar) {
            self.view
                .render(f, view_area, !self.shell.sidebar_focused());
        }
        // the windows under the popups; the command log is drawn over them, below
        if let Some(Overlay::Help(_) | Overlay::File(_)) = self.shell.overlay {
            f.render_widget(Clear, app_area);
            f.render_widget(base, app_area);
        }
        match self.shell.overlay.as_mut() {
            Some(Overlay::Help(help)) => help.render(f, app_area),
            Some(Overlay::File(window)) => window.render(f, app_area),
            _ => {}
        }
        if let Some(Overlay::Help(_) | Overlay::File(_)) = self.shell.overlay {
            self.render_close(f, app_area, Closes::Window);
        }
        if let Some(dialog) = self.visible_dialog() {
            // but the status bar, with the popup's keys
            dim(f.buffer_mut(), page_bar_area, &self.ctx.color_theme);
            dim(f.buffer_mut(), app_area, &self.ctx.color_theme);
            f.render_widget(GitDialogWidget::new(dialog, &self.ctx), app_area);
        }
        if let Some(Overlay::CommandLog(state)) = self.shell.overlay.as_mut() {
            let scrolloff = self.ctx.ui_config.common.scrolloff as usize;
            let drawn = CommandLog::new(&self.ctx.color_theme, scrolloff).render(
                app_area,
                f.buffer_mut(),
                state,
            );
            let mut layout = self.ctx.layout.borrow_mut();
            for (target, area, rows) in drawn {
                layout.record(target, area, rows);
            }
            drop(layout);
            self.render_close(f, app_area, Closes::Window);
        }
        // over the command log too, which takes the keys it lists
        if !keys.is_empty() {
            let popup = KeysPopup::new(keys, &self.ctx.color_theme);
            let area = popup.area(app_area);
            f.render_widget(popup, app_area);
            self.ctx
                .layout
                .borrow_mut()
                .record(Target::Covered, area, RowMap::None);
            // the keys finishing a sequence go once it ends
            if self.shell.app_status.pending_keys.is_empty() {
                self.render_close(f, area, Closes::KeysPopup);
            }
        }
        if let Some(menu) = self.shell.menu.as_mut() {
            let screen = f.area();
            menu.render(f.buffer_mut(), screen, &self.ctx);
        }
        let dismiss = self
            .ctx
            .short_keys(Scope::Global, &[UserEvent::DismissNotifications]);
        let theme = &self.ctx.color_theme;
        let notices = render_notices(
            &self.shell.notices,
            &dismiss,
            app_area,
            f.buffer_mut(),
            theme,
        );
        let mut layout = self.ctx.layout.borrow_mut();
        for area in notices {
            layout.record(Target::Covered, area, RowMap::None);
        }
        drop(layout);
        self.render_status_line(f, status_line_area);
        // the graph images stop where a popup covers them
        self.shell.app_status.images = crate::protocol::crop_covered_images(f.buffer_mut());
    }
}

impl App<'_> {
    // The [x] of what is drawn in `area`, closing it.
    fn render_close(&self, f: &mut Frame, area: Rect, closes: Closes) {
        if let Some(at) = render_close_button(f.buffer_mut(), area, &self.ctx.color_theme) {
            let mut layout = self.ctx.layout.borrow_mut();
            layout.record(Target::Close(closes), at, RowMap::One);
        }
    }

    // The sidebar is on the graph only, beside the commits or their details.
    fn sidebar_shown(&self) -> bool {
        !matches!(self.view, View::LocalChanges(_))
    }

    // How the sidebar shows: on a narrow screen it makes room for the page unless it has the focus.
    fn sidebar_mode(&self) -> SidebarMode {
        match self.shell.sidebar_mode {
            SidebarMode::Shown if self.shell.app_status.screen_width < NARROW_WIDTH => {
                SidebarMode::Collapsed
            }
            mode => mode,
        }
    }

    fn sidebar_collapsed(&self) -> bool {
        self.sidebar_mode() == SidebarMode::Collapsed
    }

    // The panel of the page with the focus, or the sidebar.
    fn focused_panel(&self) -> Option<ZoomPanel> {
        match self.shell.sidebar_focused() {
            true => Some(ZoomPanel::Sidebar),
            false => self.view.focused_panel(),
        }
    }

    // Whether the focused panel fills the window; one left by the focus no longer does.
    fn is_zoomed(&self) -> bool {
        let zoomed = self.ctx.layout.borrow().zoomed;
        zoomed.is_some() && zoomed == self.focused_panel()
    }

    // The sidebar on the left and the page.
    fn split_sidebar(&self, area: Rect) -> [Rect; 2] {
        let width = if !self.sidebar_shown() {
            0
        } else if self.sidebar_collapsed() {
            COLLAPSED_SIDEBAR_WIDTH.min(area.width)
        } else {
            sidebar_width(&self.ctx, area.width)
        };
        let [sidebar, page] =
            Layout::horizontal([Constraint::Length(width), Constraint::Min(0)]).areas(area);
        // the page keeps its place under a sidebar filling the window, not drawn
        match self.ctx.layout.borrow().zoomed {
            None => [sidebar, page],
            Some(ZoomPanel::Sidebar) => [area, page],
            Some(_) => [sidebar, area],
        }
    }
}

// The width of the refs sidebar, shown, in an app `total` wide: the config's, or as resized.
pub fn sidebar_width(ctx: &AppContext, total: u16) -> u16 {
    // leave the page some room on narrow terminals, unless resized
    let default = ctx.ui_config.refs.width.min(total / 3);
    let width = ctx.layout.borrow().size(Panel::Sidebar, default);
    fit_size(width, total, 10, 20)
}

// a screen narrower than this has little room for the subjects of the commits beside the sidebar
const NARROW_WIDTH: u16 = 100;

// " [1] " and the border on its right
const COLLAPSED_SIDEBAR_WIDTH: u16 = 7;

// The page bar, the app, and the status bar.
fn split_app_areas(area: Rect) -> [Rect; 3] {
    Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area)
}

// Has the next frame written over every cell of the screen, as on a cleared one but without the
// screen going blank in between: what is there without having been drawn, like what a program run
// in the terminal printed, is written over too. The frame is diffed with a buffer it differs from
// in every cell; Terminal::clear would also query the cursor position, competing with our input
// thread.
fn repaint_fullscreen<B: Backend>(terminal: &mut Terminal<B>) {
    // all the modifiers at once, which nothing draws
    for cell in &mut terminal.current_buffer_mut().content {
        cell.modifier = ratatui::style::Modifier::all();
    }
    // the next frame drawn into the other, reset, diffed with this one
    terminal.swap_buffers();
}

impl App<'_> {
    fn clear_view_image_area(&self, terminal: &DefaultTerminal) -> Result<(), std::io::Error> {
        if let Some(area) = self.view.image_clear_area(self.shell.app_status.view_area) {
            let area = area.intersection(terminal.size()?.into());
            for y in area.top()..area.bottom() {
                self.ctx.image_protocol.clear_line(y);
            }
        }
        Ok(())
    }

    fn open_detail(&mut self, tab: DetailTab) {
        if !matches!(self.view, View::List(_)) {
            return;
        }
        let Some(commit_list_state) = self.take_list_state() else {
            return;
        };
        let selected = commit_list_state.selected_commit_hash().clone();
        self.replace_view(View::of_detail(
            commit_list_state,
            selected,
            self.shell.detail_tree_views,
            self.repository,
            self.ctx.clone(),
            self.ec.sender(),
        ));
        if let View::Detail(ref mut view) = self.view {
            view.show_tab(tab);
        }
    }

    // Runs `run` with the terminal given back to it, like an editor.
    fn suspended<T>(&self, run: impl FnOnce() -> T) -> T {
        self.ec.suspend();
        let result = run();
        self.ec.resume();
        result
    }

    fn run_external(&mut self, command: &[std::ffi::OsString]) {
        let result = self.suspended(|| exec_interactive(command));
        self.shell.app_status.pending_clear = PendingClear::Screen;
        // the command may have changed files, or resolved conflicts
        self.view.refresh();
        if let Err(err) = result {
            self.ec.send(AppEvent::NotifyError(err));
        }
    }

    // Hands the event to the app, when it is one of its keys (see `register_app_keys`), else to
    // the window over everything, the focused sidebar or the page, when one of their keys works
    // there: no key works without being listed in the hints and the help.
    // A key after keys kept, see `Kept`: it follows them; esc drops them and acts at once, as it
    // never waits, see `UserEvent::never_waits`.
    fn keep_after(&mut self, key: KeyEvent) {
        let scope = self.current_scope();
        if self.ctx.keybind.event_in(scope, &key) == Some(UserEvent::Cancel) {
            self.shell.app_status.kept.clear();
            self.handle_key(key);
        } else {
            self.shell.app_status.kept.push_back(Kept::Key(key));
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        // a message shown goes with the next key, which acts as usual
        if let StatusLine::SearchResult { .. } | StatusLine::NotificationSuccess(_) =
            self.shell.app_status.status_line
        {
            self.clear_status_line();
        }

        // typed text, in a popup, a window or the page, takes the keys as they are
        if self.is_typing() {
            if !self.force_quit(&key) {
                self.type_key(key);
            }
            return;
        }
        // the key that opened a popup runs it, in the part of the app it belongs to
        if let Some(trigger) = self.dialog_trigger(&key) {
            self.handle_dialog_event(Some(trigger), key);
            return;
        }

        let scope = self.current_scope();

        // key sequences wait for their next key; the focused scope decides, like ]
        // cycling the tabs of the details where elsewhere it does nothing
        let had_pending = !self.shell.app_status.pending_keys.is_empty();
        self.shell.app_status.pending_keys.push(key);
        match self
            .ctx
            .keybind
            .resolve(scope, &self.shell.app_status.pending_keys)
        {
            SequenceMatch::Partial => {
                // a sequence finishing in nothing working here, like m with no rebase in
                // progress, does nothing
                if self.next_keys().is_empty() {
                    self.shell.app_status.pending_keys.clear();
                }
                return;
            }
            SequenceMatch::Complete(ue) => {
                self.shell.app_status.pending_keys.clear();
                self.dispatch(ue, key);
                return;
            }
            SequenceMatch::None => {
                self.shell.app_status.pending_keys.clear();
                // Esc only cancels the started sequence
                if had_pending && self.ctx.keybind.event_in(scope, &key) == Some(UserEvent::Cancel)
                {
                    return;
                }
                // otherwise the key goes on as usual
            }
        }

        match self.ctx.keybind.event_in(scope, &key) {
            Some(event) => self.dispatch(event, key),
            // a popup handles the keys bound to nothing too, see `GitDialog::handle_key`
            None if self.shell.dialog.is_some() => self.handle_dialog_event(None, key),
            None => {}
        }
    }

    fn dispatch(&mut self, event: UserEvent, key: KeyEvent) {
        if self.must_wait(event) {
            self.shell
                .app_status
                .kept
                .push_back(Kept::Event(event, key));
            return;
        }
        if self.shell.dialog.is_some() {
            self.handle_dialog_event(Some(event), key);
            return;
        }
        // on the pages, whose keys the list has
        if is_counted(event) && self.shell.menu.is_none() && self.shell.overlay.is_none() {
            if let Some(action) = self.focused_keys().sentence(event) {
                self.ctx.usage.borrow_mut().count(action);
            }
        }
        if let Some(menu) = self.shell.menu.as_mut() {
            let outcome = menu.handle_key(event);
            self.end_menu(outcome);
            return;
        }
        // esc stops the blame or timeline opening, see `must_wait`
        if event == UserEvent::Cancel && self.shell.opening.take().is_some() {
            return;
        }
        if self.app_keys().takes(event) {
            self.handle_app_event(event);
            return;
        }
        if let Some(keys) = self.overlay_keys() {
            if keys.takes(event) {
                let event = keys.meaning(event);
                match self.shell.overlay.as_mut() {
                    Some(Overlay::File(window)) => window.handle_event(event, key, self.repository),
                    Some(Overlay::Help(help)) => help.handle_event(event),
                    Some(Overlay::CommandLog(_)) => self.handle_command_log_event(event),
                    None => {}
                }
            }
            return;
        }
        if self.shell.sidebar_focused() {
            self.handle_sidebar_event(event, key);
            return;
        }
        let keys = self.view.keys();
        if !keys.takes(event) {
            return;
        }
        // moved on from the commit to select once it shows
        if event.moves_selection() && self.current_scope() == Scope::CommitList {
            self.shell.reveal = None;
        }
        match keys.meaning(event) {
            event if event.home_scope() == Scope::Graph => self.handle_graph_event(event),
            event => self.view.handle_event(event, key),
        }
    }

    // The keys of the whole app: those of the pages work wherever the focus is on them, those of
    // how things look (the keys popup, wrapping, resizing and moving the focus) over the blame and
    // the timeline too, so a page or window has them without handling them itself.
    pub fn register_app_keys(k: &mut Keys<Self>) {
        use UserEvent::*;
        let page = |app: &Self| app.shell.overlay.is_none();
        let page_or_window =
            |app: &Self| matches!(app.shell.overlay, None | Some(Overlay::File(_)));
        // the status bar of a page shows only the main keys, the others are in the keys list; a
        // window has no such list, so it shows them
        let in_window = |short: &'static str| {
            move |app: &Self| match app.shell.overlay {
                None => String::new(),
                Some(_) => short.into(),
            }
        };
        let zoomed = |app: &Self| page(app) && app.is_zoomed();
        let zoom = "Fill the window with the focused panel, or show all the panels again";
        k.add(&[ToggleZoom, Cancel], "all panels", zoom)
            .when(zoomed);
        k.quiet(&[ToggleZoom], zoom)
            .when(|app| page(app) && !zoomed(app));
        // among the first, as the status bar cuts the last ones: it has all the others
        k.add(
            &[HelpToggle],
            "keys list",
            "Search the actions of the focused panel and run one",
        )
        .when(page);
        k.add(
            &[KeysToggle],
            "keys",
            "Show/hide the keys of the focused panel",
        )
        .when(|app| !matches!(app.shell.overlay, Some(Overlay::Help(_))))
        .short(in_window("keys"));
        // with no remote, pulling on a detached HEAD or while an operation waits, unlisted but
        // saying so when pressed
        let remote_keys = [
            (Push, "push", "Push a branch to a remote"),
            (Pull, "pull", "Pull a branch of a remote"),
            (Fetch, "fetch", "Fetch from a remote"),
            (FetchAll, "", "Fetch all remotes"),
        ];
        for (event, short, long) in remote_keys {
            k.add_where(&[event], short, long, move |app| {
                let runs = !app.repository.remotes().is_empty()
                    && (event != Pull || app.repository.current_branch().is_some())
                    && !(moves_head(event) && app.repository.operation_in_progress().is_some());
                match (page(app), runs) {
                    (false, _) => Availability::Off,
                    (true, false) => Availability::Warns,
                    (true, true) => Availability::Works,
                }
            });
        }
        k.add(
            &[SwitchPage],
            "switch page",
            "Switch between local changes and the commit graph",
        )
        .when(page);
        k.quiet(&[Refresh], "Refresh").when(page);
        k.quiet(
            &[CommandLog],
            "Show the git commands run that changed the repository, with their output",
        )
        .when(page);
        k.add(
            &[ToggleWrap],
            "wrap",
            "Wrap the long lines of the diffs and file previews, or not",
        )
        .when(page_or_window)
        .short(in_window("wrap"));
        k.add(
            &[ToggleWhitespace],
            "whitespace",
            "Leave the changes of whitespace only out of the diffs and the blame, or show them; without them no hunk or line can be staged, discarded or applied",
        )
        .when(page_or_window)
        .short(in_window("whitespace"));
        k.quiet(
            &[DismissNotifications],
            "Dismiss the errors and warnings at the top right",
        )
        .when(page_or_window);
        k.quiet(
            &[ResizeLeft, ResizeRight],
            "Move the border beside the focused panel (or drag it)",
        )
        .when(|app| page_or_window(app) && !zoomed(app));
        k.quiet(
            &[ResizeUp, ResizeDown],
            "Move the border above or under the focused panel (or drag it)",
        )
        .when(|app| page_or_window(app) && !zoomed(app));
        k.quiet(
            &[FocusLeft, FocusRight, FocusUp, FocusDown],
            "Focus the panel beside, above or under the focused one",
        )
        .when(page_or_window);
        k.quiet(
            &[FocusPanel(1)],
            "Focus the refs sidebar, again to shrink/grow it",
        )
        .when(|app| app.sidebar_shown() && app.shell.overlay.is_none());
        k.quiet(&[ForceQuit, Quit], "Quit app");
    }

    // The keys of the window over everything, if any.
    fn overlay_keys(&self) -> Option<KeyList> {
        Some(match self.shell.overlay.as_ref()? {
            Overlay::File(window) => window.keys(),
            Overlay::Help(help) => help.keys(),
            Overlay::CommandLog(state) => {
                let mut keys = Keys::of(state);
                CommandLogState::register_keys(&mut keys);
                keys.list()
            }
        })
    }

    // The keys working everywhere, also in the status bar: the remotes, switching pages, the keys
    // popup and the help.
    fn app_keys(&self) -> KeyList {
        let mut keys = Keys::of(self);
        Self::register_app_keys(&mut keys);
        keys.list()
    }

    // The keys of `register_app_keys`, one implementation for every page and window.
    fn handle_app_event(&mut self, event: UserEvent) {
        match event {
            UserEvent::ForceQuit | UserEvent::Quit => self.ec.send(AppEvent::Quit),
            UserEvent::HelpToggle => self.ec.send(AppEvent::OpenHelp),
            UserEvent::Refresh => self.view.refresh(),
            UserEvent::Fetch | UserEvent::FetchAll | UserEvent::Pull | UserEvent::Push => {
                self.handle_remote_event(event);
            }
            UserEvent::ResizeLeft => self.move_border(Direction::Left),
            UserEvent::ResizeRight => self.move_border(Direction::Right),
            UserEvent::ResizeUp => self.move_border(Direction::Up),
            UserEvent::ResizeDown => self.move_border(Direction::Down),
            UserEvent::FocusLeft => self.move_focus(Direction::Left),
            UserEvent::FocusRight => self.move_focus(Direction::Right),
            UserEvent::FocusUp => self.move_focus(Direction::Up),
            UserEvent::FocusDown => self.move_focus(Direction::Down),
            UserEvent::KeysToggle => self.shell.keys_popup = !self.shell.keys_popup,
            UserEvent::CommandLog => {
                self.shell.overlay = Some(Overlay::CommandLog(CommandLogState::new()));
            }
            UserEvent::DismissNotifications => self.shell.notices.clear(),
            // esc is one of its keys only while zoomed
            UserEvent::ToggleZoom | UserEvent::Cancel => {
                let zoomed = (!self.is_zoomed()).then(|| self.focused_panel()).flatten();
                self.ctx.layout.borrow_mut().zoomed = zoomed;
            }
            UserEvent::ToggleWrap => self.ctx.wrap.set(!self.ctx.wrap.get()),
            UserEvent::ToggleWhitespace => {
                self.ctx.toggle_whitespace();
                self.view.reload_diff();
                if let Some(Overlay::File(window)) = &mut self.shell.overlay {
                    window.reload(self.repository);
                }
            }
            UserEvent::FocusPanel(1) => {
                // again on the focused sidebar, it shrinks out of the way; on a shrunk one, it grows back
                if self.shell.sidebar_mode == SidebarMode::Focused {
                    self.shell.sidebar_mode = SidebarMode::Collapsed;
                } else {
                    self.focus_sidebar();
                }
            }
            UserEvent::SwitchPage => self.switch_page(),
            _ => {}
        }
    }

    fn handle_sidebar_event(&mut self, event: UserEvent, key: KeyEvent) {
        let keys = self.sidebar_keys();
        if !keys.takes(event) {
            return;
        }
        // space applies a stash, and checks out the other refs, as it does on the graph
        let event = keys.meaning(event);
        match event {
            _ if self.shell.sidebar.handle_move(event) => self.sidebar_moved(),
            UserEvent::NavigateRight => {
                self.shell.sidebar.open_node();
                self.show_sidebar_selection();
            }
            UserEvent::NavigateLeft => {
                self.shell.sidebar.close_node();
                self.show_sidebar_selection();
            }
            UserEvent::NextSection | UserEvent::PreviousSection => {
                self.shell
                    .sidebar
                    .select_section(Toward::of(event, UserEvent::NextSection));
                self.sidebar_moved();
            }
            UserEvent::Confirm => {
                // a folder opens or closes, else back to the page showing what is selected
                if !self.shell.sidebar.toggle_node() {
                    self.reveal_sidebar_selection();
                    self.blur_sidebar();
                }
            }
            // the picked refs are cleared first
            UserEvent::Cancel if !self.shell.sidebar.picked().is_empty() => {
                self.shell.sidebar.clear_picks();
            }
            UserEvent::Cancel if self.shell.sidebar.query().search().is_some() => {
                self.shell.sidebar.query_mut().clear();
                self.ec.send(AppEvent::ClearStatusLine);
            }
            UserEvent::Cancel => {
                self.blur_sidebar();
            }
            UserEvent::Search => {
                self.shell.sidebar.start_search();
                self.send_sidebar_search_status();
            }
            UserEvent::GoToNext | UserEvent::GoToPrevious => {
                let toward = Toward::of(event, UserEvent::GoToNext);
                self.search_sidebar(SearchDirection::from(toward));
            }
            // on a ref, see `ref_command_applies`
            UserEvent::ToggleSelect => {
                if let Err(err) = self.shell.sidebar.toggle_visual() {
                    self.ec.send(AppEvent::NotifyWarn(err));
                }
            }
            UserEvent::ShortCopy | UserEvent::FullCopy => self.copy_sidebar_ref_name(),
            UserEvent::OpenInBrowser | UserEvent::CopyLink => {
                let target = match self.shell.sidebar.selection() {
                    RefSelection::Ref(NamedRef::Branch(name)) => LinkTarget::Branch(name),
                    RefSelection::Ref(NamedRef::RemoteBranch(name)) => {
                        LinkTarget::RemoteBranch(name)
                    }
                    RefSelection::Ref(NamedRef::Tag(name)) => LinkTarget::Tag(name),
                    RefSelection::Folder(RefSection::Remotes, name) => LinkTarget::Remote(name),
                    _ => return,
                };
                let action = LinkAction::of(event);
                self.ec.send(AppEvent::Link { target, action });
            }
            event @ (UserEvent::CreateRef
            | UserEvent::DeleteRef
            | UserEvent::EditRef
            | UserEvent::Select) => {
                let selection = self.shell.sidebar.selection();
                let picked = self.shell.sidebar.picked();
                if let Some(dialog) = ref_command(self.repository, event, &selection, picked) {
                    self.open_dialog(dialog);
                }
            }
            UserEvent::FocusPanel(_) => {
                // a panel of the page
                self.blur_sidebar();
                self.view.handle_event(event, key);
            }
            event if event.home_scope() == Scope::Graph => self.handle_sidebar_graph_event(event),
            _ => {}
        }
    }

    // The scope of the keys, where the focus is, see `Scope`.
    fn current_scope(&self) -> Scope {
        if self.shell.dialog.is_some() {
            return Scope::Dialog;
        }
        if self.shell.menu.is_some() {
            return Scope::Global;
        }
        match &self.shell.overlay {
            Some(Overlay::File(window)) => return window.scope(),
            // the keys list and the command log take the keys of the whole app only
            Some(Overlay::Help(_) | Overlay::CommandLog(_)) => return Scope::Global,
            None => {}
        }
        if self.shell.sidebar_focused() {
            return Scope::Sidebar;
        }
        match &self.view {
            View::List(_) => Scope::CommitList,
            View::Detail(view) => view.scope(),
            View::LocalChanges(view) => view.scope(),
            _ => Scope::Global,
        }
    }

    // The keys of the refs sidebar, see `Keys`: the commands on the selected row (or the picked
    // refs) where they work, see `ref_command_applies`, then moving about.
    pub fn register_sidebar_keys(k: &mut Keys<Self>) {
        use RefSection::*;
        use UserEvent::*;
        let applies = |event| move |app: &Self| app.sidebar_command_applies(event);
        let picks = |app: &Self| !app.shell.sidebar.picked().is_empty();
        let searched = |app: &Self| app.shell.sidebar.query().search().is_some();
        let on_stash = |app: &Self| {
            app.shell.sidebar.picked().section() == Some(Stashes)
                || matches!(app.shell.sidebar.selection(), RefSelection::Stash(_))
        };
        k.add(
            &[Cancel],
            "clear picks",
            "Clear the picked refs, then the search, else back to the page",
        )
        .when(picks);
        k.add(
            &[CreateRef],
            "new remote",
            "New remote, on a remote or the remotes header",
        )
        .when(applies(CreateRef));
        k.add(
            &[EditRef],
            "rename/upstream",
            "Rename the branch or change its upstream; edit the remote",
        )
        .when(applies(EditRef))
        .short(|app| match app.shell.sidebar.selection() {
            RefSelection::Folder(..) => "edit remote".into(),
            _ => "rename/upstream".into(),
        });
        let availability = |app: &Self, event| match app.sidebar_command_applies(event) {
            false => Availability::Off,
            true if !app.sidebar_command_works(event) => Availability::Warns,
            true => Availability::Works,
        };
        k.add_where(
            &[DeleteRef],
            "delete",
            "Delete the branches or tags, drop the stashes; remove the remote",
            move |app| availability(app, DeleteRef),
        )
        .short(|app| if on_stash(app) { "drop" } else { "delete" }.into());
        k.add(&[Select], "apply", "Apply the stash")
            .when(|app| on_stash(app) && app.sidebar_command_applies(Select));
        // the picked refs aren't commits, see `ref_command_applies`
        register_graph_commands(
            k,
            availability,
            |_| false,
            |app| app.repository.operation_in_progress().is_some(),
        );
        k.add(
            &[ToggleSelect],
            "select",
            "Select the refs from the first to the selected one, of one kind",
        )
        .when(applies(ToggleSelect))
        .short(|app| {
            if app.shell.sidebar.is_visual() {
                "end select"
            } else {
                "select"
            }
            .into()
        });
        k.add(
            &[ThisBranchOnly],
            "this branch only",
            "Show only the commits of the selected branch or remote branch, or all again",
        )
        .when(applies(ThisBranchOnly));
        k.add(
            &[ShortCopy],
            "copy name",
            "Copy the names of the picked refs, or the selected one",
        )
        .when(applies(ShortCopy));
        k.add(
            &[OpenInBrowser],
            "open in browser",
            "Open the branch (or a new pull request), the remote branch, tag or remote on the web host",
        )
        .when(applies(OpenInBrowser));
        k.add(
            &[CopyLink],
            "copy link",
            "Copy the link of the branch, remote branch, tag or remote",
        )
        .when(applies(CopyLink));
        k.add(
            &[Confirm],
            "open",
            "Open/close a node, else back to the page",
        )
        .moves(|_| true);
        k.add(
            &[Cancel],
            "clear search",
            "Clear the picked refs, then the search, else back to the page",
        )
        .when(move |app| !picks(app) && searched(app));
        k.add(
            &[Cancel],
            "back",
            "Clear the picked refs, then the search, else back to the page",
        )
        .when(move |app| !picks(app) && !searched(app));
        k.add(&[Search], "search", "Search the refs");
        k.quiet(&[GoToNext, GoToPrevious], "Go to the next/previous match")
            .when(searched);
        register_moving_keys(k, |_| true, "Move down/up");
        k.quiet(&[SelectDown, SelectUp], "Move down/up");
        k.quiet(&[NavigateRight, NavigateLeft], "Open/close the node");
        k.quiet(
            &[NextSection, PreviousSection],
            "Go to the next/previous section, opening it",
        );
        k.quiet(
            &[FocusPanel(2), FocusPanel(3), FocusPanel(4), FocusPanel(5)],
            "Focus a panel of the page",
        );
    }

    fn sidebar_keys(&self) -> KeyList {
        if self.shell.sidebar.query().is_editing() {
            return typing_keys(self.ctx.search_options.get(), SearchKind::Names);
        }
        let mut keys = Keys::of(self);
        Self::register_sidebar_keys(&mut keys);
        keys.list()
    }

    // Goes to the match of the sidebar's search in `direction`, telling how it went.
    fn search_sidebar(&mut self, direction: SearchDirection) {
        self.shell
            .sidebar
            .search(direction, self.ctx.search_options.get());
        self.sidebar_moved();
        self.send_sidebar_search_status();
    }

    fn send_sidebar_search_status(&self) {
        let sidebar = &self.shell.sidebar;
        let options = self.ctx.search_options.get();
        let status = query_or_search_status(&self.ctx, sidebar.query(), SearchKind::Names, || {
            sidebar.search_outcome(options)
        });
        self.ec.send(status);
    }

    // Whether a command applying on the sidebar row goes through too, see `ref_command_applies`:
    // none moving to or deleting the checked-out branch, those of the graph as on the ref's commit
    // (see `commit_command_works`), checking out a tag or another branch at it still.
    fn sidebar_command_works(&self, event: UserEvent) -> bool {
        use UserEvent::*;
        if !self.shell.sidebar.picked().is_empty() {
            return true;
        }
        let selection = self.shell.sidebar.selection();
        let current = match &selection {
            RefSelection::Ref(NamedRef::Branch(name)) => {
                self.repository.current_branch().as_ref() == Some(name)
            }
            _ => false,
        };
        match event {
            Checkout | Merge | Rebase | DeleteRef if current => false,
            Checkout | DeleteRef => true,
            event if event.home_scope() == Scope::Graph => self
                .sidebar_commit()
                .is_none_or(|commit| commit_command_works(self.repository, event, &[commit])),
            _ => true,
        }
    }

    // The commit of the ref selected in the sidebar, or of the detached HEAD.
    fn sidebar_commit(&self) -> Option<CommitHash> {
        match self.shell.sidebar.selection() {
            RefSelection::Stash(_) => None,
            _ => self.sidebar_target(),
        }
    }

    // The commit of the row selected in the sidebar: a ref's, a stash's or the detached HEAD.
    fn sidebar_target(&self) -> Option<CommitHash> {
        match self.shell.sidebar.selection() {
            RefSelection::Ref(named) => self.repository.ref_target(&named).cloned(),
            RefSelection::Stash(name) => self
                .repository
                .all_refs()
                .into_iter()
                .find(|r| matches!(r, crate::git::Ref::Stash { name: n, .. } if *n == name))
                .map(|r| r.target().clone()),
            RefSelection::DetachedHead => self.repository.head_commit(),
            _ => None,
        }
    }

    // Whether the event does something on the selected row of the sidebar, see
    // `ref_command_applies`.
    fn sidebar_command_applies(&self, event: UserEvent) -> bool {
        if event == UserEvent::ToggleSelect && self.shell.sidebar.is_visual() {
            return true;
        }
        let selection = self.shell.sidebar.selection();
        let picked = self.shell.sidebar.picked();
        ref_command_applies(self.repository, event, &selection, picked)
    }

    // Focuses the sidebar where the page has one, growing it back when collapsed.
    fn focus_sidebar(&mut self) {
        if self.sidebar_shown() {
            self.shell.sidebar_mode = SidebarMode::Focused;
            self.view.blur();
        }
    }

    // Gives the focus back to the page from the sidebar.
    fn blur_sidebar(&mut self) {
        if self.shell.sidebar_mode == SidebarMode::Focused {
            self.shell.sidebar_mode = SidebarMode::Shown;
        }
    }

    // The sidebar's selection moved: a visual selection leaving its section stops, saying so, and
    // the graph follows, see `show_sidebar_selection`.
    fn sidebar_moved(&mut self) {
        if let Some(message) = self.shell.sidebar.visual_outside_section() {
            self.ec.send(AppEvent::NotifyWarn(message));
        }
        self.show_sidebar_selection();
    }

    // Shows the selected ref on the graph as the sidebar moves, when `ui.refs.follow` is on.
    fn show_sidebar_selection(&mut self) {
        if self.ctx.ui_config.refs.follow {
            self.select_sidebar_selection();
        }
    }

    // Shows the selected ref on the graph; the commit details stay open, showing its commit.
    fn select_sidebar_selection(&mut self) {
        if self.loads_older_commits() {
            // selected once loaded
            self.shell.reveal = self
                .sidebar_target()
                .filter(|target| self.repository.commit(target).is_none());
        }
        let Some(name) = self.shell.sidebar.selected_git_name() else {
            return;
        };
        match &mut self.view {
            View::List(view) => view.select_ref(&name),
            View::Detail(view) => view.select_ref(&name),
            _ => {}
        }
    }

    // Shows the selected ref on the graph like `select_sidebar_selection`, unfolding the merges
    // hiding its commit first: the commit is selected once the graph is laid out again.
    fn reveal_sidebar_selection(&mut self) {
        let target = self.sidebar_target();
        let hiding = target
            .as_ref()
            .map(|target| merges_hiding(self.repository, &self.shell.folded_merges, target))
            .unwrap_or_default();
        if hiding.is_empty() {
            self.select_sidebar_selection();
            return;
        }
        for merge in &hiding {
            self.shell.folded_merges.remove(merge);
        }
        self.shell.reveal = target;
        self.regraph_if_stale();
    }

    // Selects the commit on the graph, from the blame, which closes; warns when the graph doesn't show it.
    fn show_commit(&mut self, commit: &CommitHash) {
        self.shell.overlay = None;
        // the details stay open
        if matches!(self.view, View::LocalChanges(_)) {
            self.show_graph_page();
        }
        self.blur_sidebar();
        if !self.view.select_commit(commit) {
            if self.loads_older_commits() && self.repository.commit(commit).is_none() {
                self.shell.reveal = Some(commit.clone());
                return;
            }
            let message = format!("{} isn't shown in the graph", commit.as_short_hash());
            self.ec.send(AppEvent::NotifyWarn(message));
        }
    }

    // Tab: between the local changes page and the graph, focusing the page.
    fn switch_page(&mut self) {
        // the graph page opens on the sidebar, [1], unless it was shrunk out of the way
        if matches!(self.view, View::LocalChanges(_)) {
            self.show_graph_page();
            if !self.sidebar_collapsed() {
                self.focus_sidebar();
            }
        } else {
            self.show_local_changes_page();
            self.blur_sidebar();
        }
    }

    // Shows the commit list alone, from a view showing it; returns whether it did.
    fn show_list(&mut self) -> bool {
        let Some(commit_list_state) = self.take_list_state() else {
            return false;
        };
        self.replace_view(View::of_list(
            commit_list_state,
            self.repository,
            self.ctx.clone(),
            self.ec.sender(),
        ));
        true
    }

    fn show_local_changes_page(&mut self) {
        match &self.view {
            View::LocalChanges(_) => return,
            // they open again when coming back to the graph, but a comparison
            View::Detail(view) if !view.is_comparing() => {
                self.shell.parked_details = Some((view.tab(), view.queries()));
            }
            _ => {}
        }
        let Some(commit_list_state) = self.take_list_state() else {
            return;
        };
        // as it was when left, or before a refresh
        let snapshot = self.shell.parked_local_changes.take();
        self.replace_view(View::of_local_changes(
            commit_list_state,
            LocalChangesState::restore(
                self.repository,
                self.ctx.clone(),
                snapshot,
                Some(self.ec.sender()),
            ),
            self.ctx.clone(),
            self.ec.sender(),
        ));
    }

    // The commit list, with the details when they were open before the local changes page.
    fn show_graph_page(&mut self) {
        match &self.view {
            View::List(_) => return,
            View::LocalChanges(view) => self.shell.parked_local_changes = Some(view.context()),
            _ => {}
        }
        if !self.show_list() {
            return;
        }
        if let Some((tab, queries)) = self.shell.parked_details.take() {
            self.open_detail(tab);
            // coming back to the graph, the commit list has the focus
            if let View::Detail(view) = &mut self.view {
                view.restore_queries(queries);
                view.focus_list();
            }
        }
    }

    fn copy_sidebar_ref_name(&self) {
        let picked = self.shell.sidebar.picked();
        if !picked.is_empty() {
            self.ec
                .send(AppEvent::copy("Ref Names", picked.names().join("\n")));
            return;
        }
        let (name, value) = match self.shell.sidebar.selection() {
            RefSelection::Ref(NamedRef::Branch(branch) | NamedRef::RemoteBranch(branch)) => {
                ("Branch Name", branch)
            }
            RefSelection::Ref(NamedRef::Tag(tag)) => ("Tag Name", tag),
            _ => return,
        };
        self.ec.send(AppEvent::copy(name, value));
    }

    // What a fetch or push is set to from the focused sidebar: fetching the remote of the branch,
    // remote branch or remote selected, pushing the branch; None elsewhere, where it starts from
    // the checked-out branch.
    fn sidebar_remote_from(&self, action: RemoteAction, info: &RemoteInfo) -> Option<RemoteFrom> {
        if !self.shell.sidebar_focused() {
            return None;
        }
        let remote = match self.shell.sidebar.selection() {
            RefSelection::Ref(NamedRef::Branch(branch)) if action == RemoteAction::Push => {
                return Some(RemoteFrom::Branch(branch));
            }
            RefSelection::Ref(NamedRef::Branch(branch)) => {
                info.default_remote(Some(&branch)).cloned()
            }
            RefSelection::Ref(NamedRef::RemoteBranch(name)) => {
                RemoteBranch::parse(&info.remotes, &name).map(|branch| branch.remote)
            }
            RefSelection::Folder(RefSection::Remotes, name) => Some(name),
            _ => None,
        };
        remote
            .filter(|_| action == RemoteAction::Fetch)
            .map(RemoteFrom::Remote)
    }

    // The fetch, pull and push in the menu of the sidebar row, where they work: fetch on a branch,
    // remote branch or remote, push on a branch, pull on the checked-out one.
    fn sidebar_remote_entries(&self, scope: Scope) -> Vec<MenuEntry> {
        if !self.shell.sidebar_focused() {
            return vec![];
        }
        let info = self.repository.remote_info();
        let current = matches!(
            self.shell.sidebar.selection(),
            RefSelection::Ref(NamedRef::Branch(branch)) if info.current_branch.as_ref() == Some(&branch)
        );
        let applies = |event| match event {
            UserEvent::Fetch => self
                .sidebar_remote_from(RemoteAction::Fetch, &info)
                .is_some(),
            UserEvent::Push => self
                .sidebar_remote_from(RemoteAction::Push, &info)
                .is_some(),
            UserEvent::Pull => current,
            _ => false,
        };
        let app_keys = self.app_keys();
        [UserEvent::Fetch, UserEvent::Pull, UserEvent::Push]
            .into_iter()
            .filter(|event| applies(*event))
            .filter_map(|event| {
                let (_, action) = app_keys
                    .hints()
                    .into_iter()
                    .find(|(events, _)| events.contains(&event))?;
                let keys = self.ctx.short_keys(scope, &[event]);
                Some(MenuEntry {
                    event,
                    label: KeyLabel::new(keys, action),
                })
            })
            .collect()
    }

    // Opens the fetch, pull or push popup, or fetches all remotes, for the event bound to them.
    fn handle_remote_event(&mut self, event: UserEvent) {
        let info = self.repository.remote_info();
        if info.remotes.is_empty() {
            let key = self.ctx.short_keys(Scope::Sidebar, &[UserEvent::CreateRef]);
            let how = match key.is_empty() {
                true => String::new(),
                false => format!(", add one with {key} on Remotes, beside the commit graph"),
            };
            return self.open_dialog(Err(format!("No remotes configured{how}")));
        }
        let action = match event {
            UserEvent::Fetch => RemoteAction::Fetch,
            UserEvent::Pull => RemoteAction::Pull,
            UserEvent::Push => RemoteAction::Push,
            UserEvent::FetchAll => return self.start_task(fetch_all_task()),
            _ => return,
        };
        let from = self.sidebar_remote_from(action, &info);
        let dialog = GitDialog::remote(action, info);
        let dialog = dialog.map(|dialog| match &from {
            Some(from) => dialog.set_to(from),
            None => dialog,
        });
        if dialog.as_ref().is_ok_and(|dialog| !dialog.runs_unseen()) {
            return self.open_dialog(dialog.map(GitDialog::without_trigger));
        }
        self.open_dialog(dialog);
        // pressing the key again quickly runs the command without showing the popup
        if let Some(popup) = self.shell.dialog.as_mut() {
            popup.reveal = Some((self.ctx.now)() + QUICK_RUN_DELAY);
        }
    }

    fn open_dialog(&mut self, dialog: Result<GitDialog, String>) {
        match dialog {
            // the popup would only lead to refusing its command
            Ok(dialog)
                if dialog.command().is_some_and(|task| {
                    task.is_ok_and(|task| self.blocked_by_operation(&task))
                }) => {}
            Ok(dialog) => {
                let mut dialog = dialog.on_head(self.repository.head());
                dialog.check_conflicts(self.ec.sender());
                self.shell.dialog = Some(Popup {
                    dialog,
                    reveal: None,
                });
            }
            Err(err) => self.ec.send(AppEvent::NotifyError(err)),
        }
    }

    // The event opening the popup, when `key` is its key, in the part of the app it belongs to: a
    // single key, a sequence like y l confirms with enter.
    fn dialog_trigger(&self, key: &KeyEvent) -> Option<UserEvent> {
        let trigger = self.shell.dialog.as_ref()?.dialog.trigger()?;
        (self.shell.app_status.pending_keys.is_empty()
            && self.ctx.keybind.event_in(trigger.home_scope(), key) == Some(trigger))
        .then_some(trigger)
    }

    // Whether the keys are typed as they are: into a field of the popup, a search of the window
    // or the keys list, or the page.
    fn is_typing(&self) -> bool {
        match (&self.shell.dialog, &self.shell.overlay) {
            (Some(popup), _) => popup.dialog.is_editing(),
            (None, Some(Overlay::File(window))) => window.is_typing(),
            (None, Some(Overlay::Help(help))) => help.is_typing(),
            (None, Some(Overlay::CommandLog(_))) => false,
            (None, None) => {
                self.shell.sidebar.query().is_editing() || self.view.is_capturing_keys()
            }
        }
    }

    // Types the key where `is_typing` says.
    fn type_key(&mut self, key: KeyEvent) {
        if self.must_wait(UserEvent::Unknown) {
            self.shell.app_status.kept.push_back(Kept::Typed(key));
            return;
        }
        match (&mut self.shell.dialog, &mut self.shell.overlay) {
            (Some(popup), _) => {
                // the filter of its files, else its text field
                if !popup.dialog.type_filter(&self.ctx, key) {
                    self.handle_dialog_event(None, key);
                }
            }
            (None, Some(Overlay::File(window))) => {
                window.handle_event(UserEvent::Unknown, key, self.repository)
            }
            (None, Some(Overlay::Help(help))) => help.type_key(key),
            (None, Some(Overlay::CommandLog(_))) => {}
            (None, None) if self.shell.sidebar.query().is_editing() => {
                let ctx = self.ctx.clone();
                let query = self.shell.sidebar.query_mut();
                if type_query(&ctx, query, key, SearchKind::Names) == Some(QueryKind::Search) {
                    self.search_sidebar(SearchDirection::Current);
                } else {
                    self.send_sidebar_search_status();
                }
            }
            (None, None) => self.view.handle_event(UserEvent::Unknown, key),
        }
    }

    // A key of the popup, as `event`, or typed into its field.
    fn handle_dialog_event(&mut self, event: Option<UserEvent>, key: KeyEvent) {
        let Some(Popup { dialog, .. }) = self.shell.dialog.as_mut() else {
            return;
        };
        // only its keys working there, while not typing, which takes every key
        let event = event.filter(|event| {
            dialog.is_editing() || dialog.keys(self.ctx.search_options.get()).takes(*event)
        });
        let outcome = dialog.handle_key(event, key);
        self.end_dialog(outcome);
        // any other key shows the popup it acts on
        if let Some(popup) = self.shell.dialog.as_mut() {
            popup.reveal = None;
        }
    }

    // A click on the popup shown, see `GitDialog::click`.
    fn click_dialog(&mut self, at: Cell) {
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        let Some(Hit {
            target: Target::Dialog(part),
            column,
            row,
            ..
        }) = hit
        else {
            return;
        };
        if let Some(Popup { dialog, .. }) = self.shell.dialog.as_mut() {
            let outcome = dialog.click(part, column, row);
            self.end_dialog(outcome);
        }
    }

    // The wheel at `at`, scrolling the files of the popup there, as drawn: none while the popup
    // waits to be shown.
    fn wheel_dialog(&mut self, at: Cell, toward: Toward) {
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        let Some(Hit {
            target: Target::Dialog(DialogHit::Files(field)),
            ..
        }) = hit
        else {
            return;
        };
        if let Some(Popup { dialog, .. }) = self.shell.dialog.as_mut() {
            let rows = crate::widget::style::WHEEL_ROWS as isize;
            dialog.wheel(field, toward.signed(rows));
        }
    }

    // What the popup leads to: it stays, closes, or closes running its command.
    fn end_dialog(&mut self, outcome: DialogOutcome) {
        match outcome {
            DialogOutcome::None => {}
            DialogOutcome::Close => self.shell.dialog = None,
            DialogOutcome::Quit => self.ec.send(AppEvent::Quit),
            DialogOutcome::Error(err) => self.ec.send(AppEvent::NotifyError(err)),
            DialogOutcome::Send(event) => {
                self.shell.dialog = None;
                self.ec.send(*event);
            }
        }
    }

    // Quits for the force-quit key, which works even where the keys are typed, like in a
    // popup or the commit message; returns whether it was that key.
    fn force_quit(&self, key: &KeyEvent) -> bool {
        let quit = self.ctx.keybind.event_in(Scope::Global, key) == Some(UserEvent::ForceQuit);
        if quit {
            self.ec.send(AppEvent::Quit);
        }
        quit
    }

    // What waited until `now`: the popup waiting for a second press shows, the notices go.
    fn expire(&mut self, now: Instant) {
        if let Some(popup) = self.shell.dialog.as_mut() {
            popup.reveal = popup.reveal.filter(|at| *at > now);
        }
        self.shell.notices.retain(|n| n.until > now);
    }

    // The popup, once it shows.
    fn visible_dialog(&self) -> Option<&GitDialog> {
        self.shell
            .dialog
            .as_ref()
            .filter(|popup| popup.reveal.is_none())
            .map(|popup| &popup.dialog)
    }

    // Fetches all remotes in the background like lazygit, without taking the place of the git
    // command running; a fetch, pull or push of the user waits for it, see `run_task`. Nothing is
    // said when it fails, offline say, but in the command log; the remote branches it moved show
    // once the refs are next checked, see `check_refs`.
    fn fetch_on_launch(&self) {
        let path = self.repository.path().to_path_buf();
        let task = GitTask {
            timeout: Some(LAUNCH_FETCH_TIMEOUT),
            ..fetch_all_task()
        };
        std::thread::spawn(move || run_task(&path, &task));
    }

    // Runs the git command in the background; the app is told when it finishes.
    fn start_task(&mut self, task: GitTask) {
        if self.blocked_by_operation(&task) {
            return;
        }
        // a checkout from the blame or the timeline shows the graph
        if task.moves_head() && matches!(self.shell.overlay, Some(Overlay::File(_))) {
            self.shell.overlay = None;
        }
        // a commit made clears the message box, see `finish_task`; read from git, as what the
        // command does is measured
        let head_before_commit = task
            .commits()
            .then(|| read_head_commit(self.repository.path()));
        let id = self
            .ctx
            .running_tasks
            .borrow_mut()
            .start(task.clone(), head_before_commit);
        let path = self.repository.path().to_path_buf();
        // signing may ask for a passphrase in the terminal, which the app gives back meanwhile
        if task.may_sign() && self.repository.signs() {
            let result = self.suspended(|| {
                println!("{}…", task.running);
                run_task(&path, &task)
            });
            self.shell.app_status.pending_clear = PendingClear::Screen;
            self.ec.send(AppEvent::TaskFinished {
                id,
                result,
                refusal: None,
            });
            return;
        }
        let tx = self.ec.sender();
        std::thread::spawn(move || {
            let spinning = spin(tx.clone());
            let result = run_task(&path, &task);
            let refused = task.push.as_ref().filter(|_| result.is_err());
            let refusal = refused.and_then(|to| to.refusal(&path));
            drop(spinning);
            // the app may have quit meanwhile, not waiting for it
            tx.try_send(AppEvent::TaskFinished {
                id,
                result,
                refusal,
            });
        });
    }

    // Shows what the git command `id` did; returns whether quitting waited for it, the last one
    // running.
    fn finish_task(
        &mut self,
        id: u64,
        mut result: Result<(), String>,
        refusal: Option<PushRefusal>,
    ) -> bool {
        // set by `start_task` before the command runs
        let mut running = self.ctx.running_tasks.borrow_mut();
        let Some(RunningTask {
            task,
            head_before_commit,
            ..
        }) = running.finish(id)
        else {
            return false;
        };
        let quit = running.quit_after && running.is_empty();
        drop(running);
        if let (Err(_), Some(failed)) = (&result, &task.failed) {
            result = Err(failed.clone());
        }
        // what to do about it, unless the keys pressed meanwhile would go to its popup
        if let (Some(to), Some(refusal)) = (&task.push, refusal) {
            result = Err(refusal.message(to));
            let busy = self.shell.dialog.is_some() || self.shell.overlay.is_some();
            if !busy && !self.is_typing() {
                self.offer_after(refusal, &task);
            }
        }
        // the message is committed, even when going on with a rebase stopped afterwards
        let committed = head_before_commit
            .is_some_and(|before| read_head_commit(self.repository.path()) != before);
        if committed {
            match &mut self.view {
                View::LocalChanges(view) => view.clear_draft(),
                _ => {
                    if let Some(snapshot) = self.shell.parked_local_changes.as_mut() {
                        *snapshot.commit_draft = Default::default();
                    }
                }
            }
        }
        // only the working tree changed, the page stays as it is
        if task.after == AfterTask::KeepView {
            self.ec.send(AppEvent::LocalChangesChanged);
            self.ec.send(AppEvent::outcome(result.map(|()| task.done)));
            return quit;
        }
        let typing = self.is_typing();
        if result.is_ok() && task.uses_picks {
            self.view.clear_picked_commits();
        }
        // what is left to resolve or commit is on the local changes page; read from git, as the
        // command may have stopped on conflicts. Only a command starting or going on with the
        // operation waiting goes there, not one run beside it, like a fetch.
        let to_local_changes = (result.is_ok() && task.after == AfterTask::LocalChanges)
            || (task.leads_operation() && self.repository.git_files().operation().is_some());
        // the command may have changed files or stopped on conflicts, even when it failed;
        // refreshing would interrupt typing, so then it waits for the refs to be checked once
        // typing stopped, see `check_refs`
        if let Some(mut context) = self.view.refresh_context().filter(|_| !typing) {
            // the rewritten commit stays selected
            let select = match task.after {
                AfterTask::SelectBehindHead(n) if result.is_ok() => Some(format!("HEAD~{n}")),
                _ => None,
            };
            if let Some(hash) = select.and_then(|revision| self.repository.resolve(&revision)) {
                context.list_context_mut().select = Reselect::Commit(hash);
            }
            if to_local_changes && !matches!(self.view, View::LocalChanges(_)) {
                // the details open again when coming back to the graph
                if let RefreshViewContext::Detail {
                    tab,
                    compare: None,
                    queries,
                    ..
                } = &context
                {
                    self.shell.parked_details = Some((*tab, (**queries).clone()));
                }
                // the page opens once the repository is reloaded
                let snapshot = self.shell.parked_local_changes.take().unwrap_or_default();
                context = RefreshViewContext::LocalChanges {
                    list_context: context.list_context().clone(),
                    local_changes_context: snapshot,
                };
                self.blur_sidebar();
            }
            self.ec.send(AppEvent::Refresh(context));
        }
        self.ec.send(AppEvent::outcome(result.map(|()| task.done)));
        quit
    }

    // Opens the popup for a push refused: pulling the commits the branch lacks, when it is the one
    // checked out, or pushing over those it never had.
    fn offer_after(&mut self, refusal: PushRefusal, task: &GitTask) {
        let Some(to) = &task.push else { return };
        match refusal {
            PushRefusal::Behind => {
                let info = self.repository.remote_info();
                if info.current_branch.as_ref() == Some(&to.branch) {
                    self.open_dialog(GitDialog::pull_refused(info, to));
                }
            }
            PushRefusal::NeverHad(commits) => {
                self.open_dialog(Ok(GitDialog::push_over(to, commits, task.clone())));
            }
            PushRefusal::Moved => {}
        }
    }

    // The history of the branch at the selected commit, or all of it again while it shows; while a
    // branch's only show, all of them again from a commit with no branch or several; else with no
    // branch there, which the key isn't listed for, or several, it says so, see `branches_at`.
    fn branch_only_of_commit(&mut self) {
        let Some(state) = self.view.as_list_state() else {
            return;
        };
        let shows_branch = matches!(self.shell.graph_filter, GraphFilter::BranchOnly(_));
        let branch = match &branches_at(self.repository, state.selected_commit_hash())[..] {
            [branch] => branch.clone(),
            _ if shows_branch => return self.toggle_branch_only(None),
            [] => {
                let err = "No branch at this commit to show the commits of".into();
                return self.ec.send(AppEvent::NotifyError(err));
            }
            _ => {
                let err = "Several branches at this commit, choose one in the sidebar".into();
                return self.ec.send(AppEvent::NotifyError(err));
            }
        };
        self.toggle_branch_only(Some(branch));
    }

    // Shows only the commits of `branch`, the current one for None, or all of them again when they
    // are already shown; L shows all of them again from any branch's. The current branch by its
    // name is the one L shows.
    fn toggle_branch_only(&mut self, branch: Option<NamedRef>) {
        let current = self.repository.current_branch().map(NamedRef::Branch);
        let current = current.as_ref();
        self.shell.graph_filter = match &self.shell.graph_filter {
            GraphFilter::BranchOnly(shown)
                if branch.is_none()
                    || shown.as_ref().or(current) == branch.as_ref().or(current) =>
            {
                GraphFilter::All
            }
            _ => GraphFilter::BranchOnly(branch),
        };
        self.view.refresh();
    }

    // The commands of the commit graph, see `graph_command`.
    fn handle_graph_event(&mut self, event: UserEvent) {
        // showing all the commits again keeps the picked ones, and their diff
        let shows_all = matches!(self.shell.graph_filter, GraphFilter::BranchOnly(_));
        if !(event == UserEvent::ActiveBranchOnly && shows_all) && self.refused_while_diffing(event)
        {
            return;
        }
        if event == UserEvent::ThisBranchOnly {
            return self.branch_only_of_commit();
        }
        if event == UserEvent::ActiveBranchOnly {
            return self.toggle_branch_only(None);
        }
        let Some(state) = self.view.as_list_state() else {
            return;
        };
        let selected = state.selected_commit_hash().clone();
        let picked = state.picked_commit_hashes().to_vec();
        let command = graph_command(self.repository, event, selected, picked);
        self.run_graph_command(command);
    }

    // The commands of the commit graph on the branch, remote branch or tag selected in the
    // sidebar, see `ref_graph_command`.
    fn handle_sidebar_graph_event(&mut self, event: UserEvent) {
        // the current branch's, wherever
        if event == UserEvent::ActiveBranchOnly {
            return self.handle_graph_event(event);
        }
        if self.refused_while_diffing(event) {
            return;
        }
        if event == UserEvent::ThisBranchOnly {
            // a branch or remote branch, see `ref_command_applies`
            if let RefSelection::Ref(branch) = self.shell.sidebar.selection() {
                self.toggle_branch_only(Some(branch));
            }
            return;
        }
        if event == UserEvent::Diff {
            let selection = self.shell.sidebar.selection();
            // there are some, see `ref_command_applies`
            let Some(refs) = diff_refs(&selection, self.shell.sidebar.picked()) else {
                return;
            };
            match self.sidebar_compare(&refs) {
                Ok(compare) => self.request_ref_compare(compare),
                Err(err) => self.ec.send(AppEvent::NotifyError(err)),
            }
            return;
        }
        // a branch, remote branch or tag, see `ref_command_applies`; or the row of a detached
        // HEAD, its commit
        let selected = match self.shell.sidebar.selection() {
            RefSelection::Ref(named) => named,
            RefSelection::DetachedHead => {
                if let Head::Detached { target } = self.repository.head() {
                    let command = graph_command(self.repository, event, target.clone(), vec![]);
                    self.run_graph_command(command);
                }
                return;
            }
            _ => return,
        };
        let Some(target) = self.sidebar_commit() else {
            return;
        };
        let command = ref_graph_command(self.repository, event, &selected, target);
        self.run_graph_command(command);
    }

    // Moves the border beside the focused panel with alt-left and alt-right (the sidebar, or the
    // files beside a diff), the one above or under it with alt-up and alt-down.
    fn move_border(&self, direction: Direction) {
        let (size, step) = match direction {
            Direction::Left => (Size::Width, -2),
            Direction::Right => (Size::Width, 2),
            Direction::Up => (Size::Height, -1),
            Direction::Down => (Size::Height, 1),
        };
        let sidebar = (!self.sidebar_collapsed() && size == Size::Width).then_some(Panel::Sidebar);
        // the window over everything, else the sidebar or the page with the focus
        let panel = match &self.shell.overlay {
            Some(Overlay::File(window)) => window.resizable_panel(size),
            _ if self.shell.sidebar_focused() => sidebar,
            _ => self.view.resizable_panel(size).or(sidebar),
        };
        if let Some(panel) = panel {
            self.ctx.layout.borrow_mut().move_border(panel, step);
        }
    }

    // Moves the focus to the panel that way: the sidebar on the left of the page, the page on its
    // right, else between the panels of the page.
    fn move_focus(&mut self, direction: Direction) {
        if let Some(Overlay::File(window)) = self.shell.overlay.as_mut() {
            window.move_focus(direction);
        } else if self.shell.sidebar_focused() {
            if direction == Direction::Right {
                self.blur_sidebar();
            }
        } else if !self.view.move_focus(direction) && direction == Direction::Left {
            self.focus_sidebar();
        }
    }

    // Whether a diff of two commits or refs is open, also under the details of one of its commits.
    fn is_diffing(&self) -> bool {
        matches!(self.shell.graph_filter, GraphFilter::Compare { .. })
            || matches!(&self.view, View::Detail(view) if view.is_comparing())
    }

    // Whether `event` would open another diff, or change the commits shown, while a diff is
    // open; tells so when it does.
    fn refused_while_diffing(&self, event: UserEvent) -> bool {
        let refused = matches!(
            event,
            UserEvent::Diff | UserEvent::ActiveBranchOnly | UserEvent::ThisBranchOnly
        ) && self.is_diffing();
        if refused {
            let msg = "A diff is open, close it first (esc)".to_string();
            self.ec.send(AppEvent::NotifyWarn(msg));
        }
        refused
    }

    // Whether the task moves or rewrites HEAD while a rebase, merge, cherry-pick or revert waits to
    // be continued or aborted, which git refuses or tangles up; tells so when it does.
    fn blocked_by_operation(&self, task: &GitTask) -> bool {
        let Some(operation) = task
            .moves_head()
            .then(|| self.repository.operation_in_progress())
            .flatten()
        else {
            return false;
        };
        let msg = format!(
            "A {} is in progress, continue or abort it on the local changes page first",
            operation.name()
        );
        self.ec.send(AppEvent::NotifyWarn(msg));
        true
    }

    // The refs to diff from the sidebar: the two picked ones, else HEAD and the picked or
    // selected one.
    fn sidebar_compare(&self, refs: &[NamedRef]) -> Result<Compare, String> {
        let head = || {
            self.repository
                .current_branch()
                .map_or(Rev::Head, |branch| Rev::Ref(NamedRef::Branch(branch)))
        };
        let (base, target) = match refs {
            [one] => (head(), Rev::Ref(one.clone())),
            [one, two] => (Rev::Ref(one.clone()), Rev::Ref(two.clone())),
            more => return Err(format!("Diff compares two refs, {} are picked", more.len())),
        };
        if base == target {
            return Err(format!(
                "{} is checked out, there is nothing to compare",
                base.shown()
            ));
        }
        Ok(Compare { base, target })
    }

    // Diffs refs from the sidebar: the graph is loaded again with only their history, showing
    // their comparison, see `end_stale_ref_compare`.
    fn request_ref_compare(&mut self, compare: Compare) {
        let Some(context) = self.view.refresh_context() else {
            return;
        };
        // the local changes page is kept as it was, for coming back to it
        if let View::LocalChanges(view) = &self.view {
            self.shell.parked_local_changes = Some(view.context());
        }
        // the history shown before, going back to it once the comparison closes
        let before = match std::mem::take(&mut self.shell.graph_filter) {
            GraphFilter::Compare { before, .. } => before,
            filter => Box::new(filter),
        };
        // reloaded for the history of both, opening their comparison like after any reload
        let shown = compare.clone();
        self.shell.graph_filter = GraphFilter::Compare {
            refs: compare,
            before,
        };
        self.shell.sidebar.clear_picks();
        self.blur_sidebar();
        self.ec.send(AppEvent::Refresh(RefreshViewContext::Detail {
            list_context: context.list_context().clone(),
            tab: DetailTab::Changes,
            compare: Some(shown),
            // the changes of the comparison have it, like one opened from the graph
            focus: DetailFocus::Files,
            queries: Box::default(),
        }));
    }

    // The mouse: a border pressed is dragged, as drawn in the last frame; else what it does, see
    // `handle_gesture`.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        // what it points at may move once the keys waiting act, see `Kept`
        if !self.shell.app_status.kept.is_empty() {
            return;
        }
        let (x, y) = (mouse.column, mouse.row);
        let over = self.shell.dialog.is_some() || self.shell.menu.is_some();
        if self.drag_thumb(mouse, over) {
            return;
        }
        let mut layout = self.ctx.layout.borrow_mut();
        // what is drawn on a border, like the tabs of the details, takes the click; a popup or the
        // menu takes the mouse, no border moving under it, but one opening during a drag ends it
        let border = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                !over && layout.hit(x, y).is_none_or(|hit| hit.border) && layout.press(x, y)
            }
            MouseEventKind::Drag(MouseButton::Left) => !over && layout.drag_to(x, y),
            MouseEventKind::Up(MouseButton::Left) => layout.release(),
            _ => false,
        };
        drop(layout);
        if border {
            // a click on a border focuses its panel, as on any border; a drag only resizes
            match mouse.kind {
                MouseEventKind::Down(_) => self.shell.press = Some(Press::Border(Cell { x, y })),
                MouseEventKind::Up(_) => {
                    if let Some(Press::Border(at)) = self.shell.press.take() {
                        if !self.click_message(at) && self.end_typing() {
                            self.point(at, OnPicks::Keep);
                        }
                    }
                }
                _ => self.shell.press = None,
            }
            return;
        }
        let Some(gesture) = self.shell.pointer.gesture(mouse, (self.ctx.now)()) else {
            return;
        };
        let (Gesture::Click(at) | Gesture::DoubleClick(at)) = gesture else {
            return self.handle_gesture(gesture);
        };
        let button = matches!(
            self.ctx
                .layout
                .borrow()
                .hit(at.x, at.y)
                .map(|hit| hit.target),
            Some(Target::Close(_) | Target::CommitButton | Target::AmendCheck)
        );
        let (dialog, menu) = (self.shell.dialog.is_some(), self.shell.menu.is_some());
        self.handle_gesture(gesture);
        // a click on a button, or closing the popup or the menu, changes what is under it: a second
        // one there soon after does nothing, rather than act on what shows there next
        let closed = (dialog && self.shell.dialog.is_none()) || (menu && self.shell.menu.is_none());
        if button || closed {
            self.shell.pointer.clicked_button();
        }
    }

    // A scrollbar's thumb pressed focuses its panel, then dragged scrolls it as the wheel does, by
    // the rows the thumb moved over; returns whether the mouse was on one.
    // A press ends the drag before, whose release may not have come, outside the terminal; a popup
    // or the menu opening during the drag ends it, as it does a border's.
    fn drag_thumb(&mut self, mouse: MouseEvent, over: bool) -> bool {
        let (x, y) = (mouse.column, mouse.row);
        let thumb = |press: Option<Press>| matches!(press, Some(Press::Thumb(_)));
        if matches!(mouse.kind, MouseEventKind::Down(_)) || (over && thumb(self.shell.press)) {
            self.shell.press = None;
        }
        let thumb = thumb(self.shell.press);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if !over => {
                let Some(thumb) = self.ctx.layout.borrow().thumb(x, y) else {
                    return false;
                };
                if !self.end_typing() {
                    return true;
                }
                self.point(Cell { x, y }, OnPicks::Keep);
                let shown = thumb.offset;
                self.shell.press = Some(Press::Thumb(ThumbDrag {
                    thumb,
                    from: y,
                    shown,
                }));
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(Press::Thumb(drag)) = self.shell.press.as_mut() else {
                    return false;
                };
                let offset = drag.thumb.offset_moved(y as isize - drag.from as isize);
                let rows = offset as isize - drag.shown as isize;
                drag.shown = offset;
                if rows != 0 {
                    self.run_event(UserEvent::Wheel(rows));
                }
                true
            }
            // a drag of rows ends in `handle_gesture`
            MouseEventKind::Up(MouseButton::Left) if thumb => {
                self.shell.press = None;
                true
            }
            _ => false,
        }
    }

    // While typing, a click elsewhere ends it as esc does; returns whether the click acts where it
    // is after, focusing it there: in the commit message, kept, it does; in a search, which esc may
    // clear, a click only ends it.
    fn end_typing(&mut self) -> bool {
        if !self.is_typing() {
            return true;
        }
        let message = self.view.is_typing_message();
        self.type_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        if !message {
            self.shell.pointer.cancel();
        }
        message
    }

    // What the mouse does, as the keys would on what it points at, see `Gesture`: with a popup
    // open, only a click on it, and the wheel on its files; while typing, a click only ends it, as
    // esc does.
    fn handle_gesture(&mut self, gesture: Gesture) {
        use UserEvent::*;
        if self.shell.dialog.is_some() {
            match gesture {
                Gesture::Click(at) | Gesture::DoubleClick(at) => self.click_dialog(at),
                Gesture::Wheel { at, toward } => self.wheel_dialog(at, toward),
                _ => {}
            }
            return;
        }
        if self.shell.menu.is_some() {
            self.menu_gesture(gesture);
            return;
        }
        if self.drag_message(gesture) {
            return;
        }
        if self.is_typing() {
            let message = self.view.is_typing_message();
            // in the commit message, a click on it types there
            if let Gesture::Click(at) | Gesture::DoubleClick(at) = gesture {
                if message && self.click_message(at) {
                    return;
                }
            }
            if matches!(
                gesture,
                Gesture::Wheel { .. }
                    | Gesture::Hover(_)
                    | Gesture::DragTo(_)
                    | Gesture::DragEnd(_)
            ) {
                return;
            }
            if !self.end_typing() {
                return;
            }
        }
        // on empty space a click only focuses; on nothing, it is no first click of a double click
        let on_row = |hit: Option<Hit>| hit.is_some_and(|hit| hit.row.is_some());
        match gesture {
            Gesture::Click(at) | Gesture::DoubleClick(at)
                if self.click_message(at) || self.click_button(at) => {}
            Gesture::Click(at) => {
                let hit = self.point(at, OnPicks::Keep);
                if hit.is_none() {
                    self.shell.pointer.cancel();
                }
                if hit.is_some_and(|hit| hit.target == Target::Commits && hit.row.is_some()) {
                    self.click_commit();
                } else if on_row(hit) && !hit.is_some_and(|hit| hit.target.enter_leaves()) {
                    self.run_event(Confirm);
                    // the focus stays on the panel clicked, where Enter would leave it: a file's
                    // diff shows beside it, a ref's commit on the graph; Enter goes there
                    if let Some(hit) = hit {
                        self.point_hit(hit, OnPicks::Keep);
                    }
                }
            }
            Gesture::DoubleClick(at) => {
                let hit = self.point(at, OnPicks::ClearUnlessPicked);
                if on_row(hit) {
                    let leaves = hit.is_some_and(|hit| hit.target.enter_leaves());
                    self.run_event(if leaves { Confirm } else { Select });
                }
            }
            // v v on the row, which toggles its pick
            Gesture::CtrlClick(at) => {
                if on_row(self.point(at, OnPicks::Keep)) {
                    self.run_event(ToggleSelect);
                    self.run_event(ToggleSelect);
                }
            }
            Gesture::RightClick(at) => {
                if self.point(at, OnPicks::ClearUnlessPicked).is_some() {
                    self.open_menu(at);
                }
            }
            // v where pressed, moving with the pointer, v where released
            Gesture::DragStart { from, to } => {
                let hit = self.point(from, OnPicks::StartRange);
                let rows = hit.filter(|hit| hit.row.is_some()).map(|hit| hit.target);
                self.shell.press = rows.map(Press::Rows);
                if rows.is_some() && !self.picking() {
                    self.run_event(ToggleSelect);
                }
                self.drag_to(to);
            }
            Gesture::DragTo(at) => self.drag_to(at),
            Gesture::DragEnd(at) => {
                self.drag_to(at);
                if matches!(self.shell.press.take(), Some(Press::Rows(_))) && self.picking() {
                    self.run_event(ToggleSelect);
                }
            }
            Gesture::Wheel { at, toward } => {
                let hit = self.ctx.layout.borrow().hit(at.x, at.y);
                // the pages and the tabs have no selection to move
                let bar = |target| {
                    matches!(
                        target,
                        Target::LocalChangesPage | Target::GraphPage | Target::DetailTab(_)
                    )
                };
                let hit = hit.filter(|hit| !bar(hit.target));
                let hit = hit.map(|hit| Hit { row: None, ..hit });
                if hit.is_some_and(|hit| self.point_hit(hit, OnPicks::Keep)) {
                    let rows = crate::widget::style::WHEEL_ROWS as isize;
                    self.run_event(Wheel(toward.signed(rows)));
                }
            }
            Gesture::Hover(_) => {}
        }
    }

    // Runs the button at `at`: an [x] closes what it is on, [Commit] commits as its key, unless
    // there is nothing to, the amend checkbox toggles amending as its key; returns whether a button
    // is there.
    fn click_button(&mut self, at: Cell) -> bool {
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        match hit.map(|hit| hit.target) {
            Some(Target::Close(Closes::Details)) => self.ec.send(AppEvent::CloseDetail),
            Some(Target::Close(Closes::Window)) => self.shell.overlay = None,
            Some(Target::Close(Closes::KeysPopup)) => self.shell.keys_popup = false,
            Some(Target::Close(Closes::BranchOnly)) => self.ec.send(AppEvent::ShowAllCommits),
            Some(Target::CommitButton) => {
                if self.view.can_commit() {
                    self.run_event(UserEvent::Commit);
                }
            }
            Some(Target::AmendCheck) => self.run_event(UserEvent::ToggleAmend),
            _ => return false,
        }
        true
    }

    // A click on a commit shows its details below the list (over a diff, see `park_compare`), as
    // Enter does, but the focus stays on the list, as on any panel clicked; the details open from
    // an event Enter sends, which would focus them after the click.
    fn click_commit(&mut self) {
        match self.view {
            // at once, to focus the list after
            View::List(_) => self.open_detail(DetailTab::Info),
            _ => self.run_event(UserEvent::Confirm),
        }
        if let View::Detail(view) = &mut self.view {
            view.focus_list();
        }
    }

    // Types in the box of the commit message at `at`, its border included, as space does there, the
    // caret where clicked on its text; returns whether one is there.
    fn click_message(&mut self, at: Cell) -> bool {
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        let message = |hit: &Hit| matches!(hit.target, Target::Commit(_));
        let Some(hit) = hit.filter(message) else {
            return false;
        };
        if self.point_hit(hit, OnPicks::Keep) {
            if let View::LocalChanges(view) = &mut self.view {
                view.click_message(at.x, at.y);
            }
            self.run_event(UserEvent::Select);
        }
        true
    }

    // A drag from the commit message selects its text, which is copied once released and stays
    // selected, to type over or delete; returns whether the gesture is part of one.
    fn drag_message(&mut self, gesture: Gesture) -> bool {
        let dragging = matches!(self.shell.press, Some(Press::Message));
        let to = match gesture {
            Gesture::DragStart { from, to } if self.click_message(from) => {
                self.shell.press = Some(Press::Message);
                to
            }
            Gesture::DragTo(to) | Gesture::DragEnd(to) if dragging => to,
            _ => return false,
        };
        let View::LocalChanges(view) = &mut self.view else {
            return true;
        };
        view.drag_message(to.x, to.y);
        if let Gesture::DragEnd(_) = gesture {
            self.shell.press = None;
            if let Some(text) = view.selected_message() {
                self.copy_to_clipboard("selected text".into(), text);
            }
        }
        true
    }

    // Opens the menu of the actions of the focused panel at `at`, as the status bar lists them but
    // the moves; none when nothing works there.
    fn open_menu(&mut self, at: Cell) {
        let scope = self.current_scope();
        let entries = self
            .panel_keys()
            .menu_hints()
            .into_iter()
            .filter(|(events, _)| !left_out_of_menu(events[0]))
            // in the sidebar, this branch only of the row, the current branch's being no row's
            .filter(|(events, _)| {
                events[0] != UserEvent::ActiveBranchOnly || !self.shell.sidebar_focused()
            })
            .map(|(events, action)| MenuEntry {
                event: events[0],
                label: KeyLabel::new(self.ctx.short_keys(scope, &events), action),
            })
            .chain(self.sidebar_remote_entries(scope))
            .collect();
        self.shell.menu = ActionMenu::new(entries, at);
        self.ec.set_hover(self.shell.menu.is_some());
    }

    // What a key or the mouse did in the menu: closed it, or runs an action where the focus is.
    fn end_menu(&mut self, outcome: MenuOutcome) {
        if outcome == MenuOutcome::Stay {
            return;
        }
        self.shell.menu = None;
        self.ec.set_hover(false);
        if outcome == MenuOutcome::Quit {
            self.ec.send(AppEvent::Quit);
        }
        if let MenuOutcome::Run(event) = outcome {
            self.run_event(event);
            // no second press of its key to wait for
            if let Some(popup) = self.shell.dialog.as_mut() {
                popup.reveal = None;
            }
        }
    }

    // The mouse while the menu is open: hovering selects an entry, a click runs it; a click
    // outside closes it, and a right click there opens it there.
    fn menu_gesture(&mut self, gesture: Gesture) {
        let Some(menu) = self.shell.menu.as_mut() else {
            return;
        };
        let ctx = self.ctx.clone();
        let row = |at: Cell| {
            let hit = ctx.layout.borrow().hit(at.x, at.y);
            hit.filter(|hit| hit.target == Target::Menu)
                .map(|hit| hit.row)
        };
        let outcome = match gesture {
            Gesture::Hover(at) => {
                if let Some(Some(row)) = row(at) {
                    menu.select(row);
                }
                MenuOutcome::Stay
            }
            Gesture::Wheel { toward, .. } => menu.handle_key(match toward {
                Toward::Next => UserEvent::NavigateDown,
                Toward::Previous => UserEvent::NavigateUp,
            }),
            Gesture::DragTo(_) | Gesture::DragEnd(_) => MenuOutcome::Stay,
            Gesture::Click(at) | Gesture::DoubleClick(at) if row(at).is_some() => {
                match row(at).flatten().and_then(|row| menu.event(row)) {
                    Some(event) => MenuOutcome::Run(event),
                    None => MenuOutcome::Stay,
                }
            }
            _ => MenuOutcome::Close,
        };
        self.end_menu(outcome);
        if let Gesture::RightClick(at) = gesture {
            if row(at).is_none() {
                self.handle_gesture(gesture);
            }
        }
    }

    // Focuses the panel at `at` as drawn in the last frame and selects its row there; returns
    // what is there, None where nothing takes a click.
    fn point(&mut self, at: Cell, picks: OnPicks) -> Option<Hit> {
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        if picks == OnPicks::ClearUnlessPicked {
            self.clear_picks_off(hit.map(|hit| hit.target));
        }
        let hit = hit?;
        self.point_hit(hit, picks).then_some(hit)
    }

    // Clears the picks of every panel but the one of `target`, clicked (None, off them all), whose
    // own `point` keeps those clicked on, see `OnPicks`: a click anywhere off the picks clears them.
    // A diff open stays, its commits or refs no longer picked; a window over the page takes the
    // clicks, the page's picks staying under it, see `point_hit`.
    fn clear_picks_off(&mut self, target: Option<Target>) {
        match &mut self.shell.overlay {
            Some(Overlay::File(window)) => return window.clear_picks_off(target),
            Some(_) => return,
            None => {}
        }
        if target != Some(Target::Sidebar) {
            self.shell.sidebar.clear_picks();
        }
        self.view.clear_picks_off(target);
    }

    fn point_hit(&mut self, hit: Hit, picks: OnPicks) -> bool {
        if hit.target == Target::Covered {
            return false;
        }
        // the pages, as the key switching them
        let page = match hit.target {
            Target::LocalChangesPage => Some(true),
            Target::GraphPage => Some(false),
            _ => None,
        };
        if let Some(local_changes) = page {
            if local_changes == matches!(self.view, View::LocalChanges(_)) {
                return true;
            }
            self.run_event(UserEvent::SwitchPage);
            return true;
        }
        // a window over the page takes the clicks on it
        match self.shell.overlay.as_mut() {
            Some(Overlay::File(window)) => {
                return window.point(hit.target, hit.row, picks);
            }
            Some(Overlay::Help(help)) => return help.point(hit.target, hit.row),
            Some(Overlay::CommandLog(state)) => return state.point(hit.target, hit.row),
            None => {}
        }
        if hit.target != Target::Sidebar {
            let pointed = self.view.point(hit.target, hit.row, picks);
            if pointed {
                self.blur_sidebar();
            }
            return pointed;
        }
        self.focus_sidebar();
        self.shell.sidebar.point(hit.row, picks);
        if hit.row.is_some() {
            self.sidebar_moved();
        }
        true
    }

    // The row of the panel being dragged in at `at`; elsewhere the drag picks nothing more.
    fn drag_to(&mut self, at: Cell) {
        let Some(Press::Rows(target)) = self.shell.press else {
            return;
        };
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        if let Some(hit) = hit.filter(|hit| hit.target == target && hit.row.is_some()) {
            self.point_hit(hit, OnPicks::Keep);
        }
    }

    // Whether the focused list is picking from where a visual selection started.
    fn picking(&self) -> bool {
        match &self.shell.overlay {
            Some(Overlay::File(window)) => window.is_visual(),
            Some(_) => false,
            None if self.shell.sidebar_focused() => self.shell.sidebar.is_visual(),
            None => self.view.is_visual(),
        }
    }

    // Runs `event` where the focus is, as its key would.
    // What the mouse does, as the keys would: nothing on what still loads, rather than acting
    // once it is loaded on what moved there meanwhile.
    fn run_event(&mut self, event: UserEvent) {
        if self.must_wait(event) {
            return;
        }
        self.dispatch(event, KeyEvent::new(KeyCode::Null, KeyModifiers::NONE));
    }

    // Whether `event` waits for what the page or the window it goes to loads in the background:
    // kept until then, see `Kept`. After keys kept, it follows them; the force quit doesn't wait.
    fn must_wait(&mut self, event: UserEvent) -> bool {
        use UserEvent::*;
        if event.never_waits() {
            return false;
        }
        if !self.shell.app_status.kept.is_empty() {
            return true;
        }
        if let Some(popup) = &self.shell.dialog {
            return popup.dialog.waits_for(event);
        }
        if self.shell.menu.is_some() {
            return false;
        }
        // the app's own keys act on no page, but moving the focus in it and
        // loading its diff again; they and the sidebar's
        // wait for the files staged meanwhile, whose result leaving the page would drop
        let staging = self.view.is_files_loading();
        let acts_on_page = matches!(
            event,
            FocusLeft | FocusRight | FocusUp | FocusDown | ToggleWhitespace
        );
        if self.app_keys().takes(event) && !acts_on_page {
            return staging;
        }
        // the keys of the page wait for the blame or timeline opening over it, which takes them
        if self.shell.opening.is_some() {
            return true;
        }
        match &self.shell.overlay {
            Some(Overlay::File(window)) => return window.waits_for(event),
            Some(_) => return false,
            None => {}
        }
        if self.waits_for_older_commits(event) {
            return true;
        }
        if self.shell.sidebar_focused() {
            return staging;
        }
        // what a key moving the selection left to load starts loading, unless this one moves it
        // on too: a held key loads the row it stops on, once drawn
        if !event.moves_selection() {
            self.view.load_in_background();
        }
        // a key acting on the search's matches finds them without waiting for typing to settle;
        // those typed into it don't
        let waits = self.view.waits_for(event);
        if waits {
            self.view.search_now();
        }
        waits
    }

    // Whether the app shows the newest commits while the older ones load, see
    // `Repository::is_newest_only`; not once loading them failed.
    fn loads_older_commits(&self) -> bool {
        self.repository.is_newest_only() && self.shell.reload.is_some()
    }

    // Whether `event` looks among the older commits still loading: searching, going to the last
    // commit or to a parent not loaded, folding a merge of one, or acting on the commit of a ref
    // not loaded.
    fn waits_for_older_commits(&self, event: UserEvent) -> bool {
        use UserEvent::*;
        if !self.loads_older_commits() {
            return false;
        }
        let missing = |hash: &CommitHash| self.repository.commit(hash).is_none();
        match (self.current_scope(), event) {
            (Scope::CommitList, Search | GoToNext | GoToPrevious | GoToBottom) => true,
            (Scope::CommitList, GoToParent | NavigateLeft | NavigateRight) => {
                self.view.as_list_state().is_some_and(|list| {
                    let selected = list.selected_commit_hash();
                    self.repository.parents_hash(selected).iter().any(missing)
                })
            }
            (Scope::Sidebar, event) if event == Confirm || event.home_scope() == Scope::Graph => {
                self.sidebar_target().as_ref().is_some_and(missing)
            }
            _ => false,
        }
    }

    // Runs the keys kept, see `Kept`, while what they act on is loaded; returns whether it ran one.
    fn run_kept(&mut self) -> bool {
        let mut ran = false;
        while let Some(first) = self.shell.app_status.kept.pop_front() {
            // kept again, it goes back in front of the others
            let rest = std::mem::take(&mut self.shell.app_status.kept);
            match first {
                Kept::Event(event, key) => self.dispatch(event, key),
                Kept::Typed(key) => self.type_key(key),
                Kept::Key(key) => self.handle_key(key),
                Kept::Paste(text) => self.paste(&text),
            }
            let waits = !self.shell.app_status.kept.is_empty();
            self.shell.app_status.kept.extend(rest);
            if waits {
                break;
            }
            ran = true;
        }
        ran
    }

    fn run_graph_command(&mut self, command: Option<Result<GraphCommand, String>>) {
        match command {
            None => {}
            Some(Ok(GraphCommand::Dialog(dialog))) => self.open_dialog(Ok(*dialog)),
            Some(Ok(GraphCommand::AmendHead)) => self.amend_on_local_changes(),
            Some(Ok(GraphCommand::Compare(compare))) => self.open_compare(compare),
            Some(Err(err)) => self.ec.send(AppEvent::NotifyError(err)),
        }
    }

    // Whether reloading in the background would get in the way, like lazygit pausing its refreshes:
    // while a git command runs, but those only talking to a remote (as lazygit's push, pull and
    // fetch), the local changes are staged, a popup is open or something is being typed or
    // confirmed.
    fn refresh_paused(&self) -> bool {
        let running = self.ctx.running_tasks.borrow();
        running.iter().any(|running| !running.task.is_remote())
            || self.view.is_files_loading()
            || self.shell.dialog.is_some()
            || self.is_typing()
    }

    // Reloads everything when the refs, HEAD or the operation in progress changed since they were
    // loaded, from outside the app, like lazygit.
    fn check_refs(&mut self, snapshot: String) {
        let previous = self.shell.refs_snapshot.replace(snapshot);
        // the reload running sees what changed, or the check after it does, as it takes the
        // refs as it loaded them
        if self.shell.reload.is_some() {
            return;
        }
        if previous.is_some_and(|p| Some(&p) != self.shell.refs_snapshot.as_ref()) {
            self.view.refresh();
        }
    }

    // Lays the graph out again with the merges folded now, unless the graph shows them so, like
    // after a merge folded and unfolded again: on another thread, the app going on meanwhile, the
    // layout running before stopping. Once it lands, the app is made again on it, see
    // `AppEvent::Regraphed`. A reload lays the graph out with the merges folded when it started;
    // made again on it, the app lays it out again for those folded since.
    fn regraph_if_stale(&mut self) {
        if let Some(running) = self.shell.regraph.take() {
            running.cancel.cancel();
        }
        let shown = self.view.as_list_state().map(CommitListState::folded);
        if shown.is_some_and(|f| *f != self.shell.folded_merges) {
            self.start_regraph();
        }
    }

    fn start_regraph(&mut self) {
        let cancel = Cancel::default();
        self.shell.regraph = Some(PendingRegraph {
            started: Instant::now(),
            cancel: cancel.clone(),
        });
        let repository = Arc::clone(self.repository);
        let primary_branch = self.load_options.primary_branch.clone();
        let folded = self.shell.folded_merges.clone();
        let tx = self.ec.sender();
        std::thread::spawn(move || {
            let spinning = spin(tx.clone());
            let layout =
                GraphLayout::calc(&repository, primary_branch.as_deref(), &folded, &cancel);
            drop(spinning);
            // the app may have quit meanwhile; stopped, it has nothing to show
            if let Some(layout) = layout {
                tx.try_send(AppEvent::Regraphed {
                    from: repository,
                    layout: Box::new(layout),
                });
            }
        });
    }

    // Loads the repository again on another thread, the app going on meanwhile; once it lands, the
    // app is made again on it showing what `restore` says. Asked again meanwhile, it loads again,
    // keeping where a command asked to go.
    fn start_reload(&mut self, restore: Restore) {
        let started = self
            .shell
            .reload
            .as_ref()
            .map_or_else(Instant::now, |p| p.started);
        let before = self.shell.reload.take();
        if let Some(before) = &before {
            before.cancel.cancel();
        }
        let restore = match (before, restore) {
            (
                Some(PendingReload {
                    restore: given @ Restore::Given(_),
                    ..
                }),
                Restore::Current(_),
            ) => given,
            (_, restore) => restore,
        };
        self.shell.reload_generation += 1;
        let generation = self.shell.reload_generation;
        let cancel = Cancel::default();
        self.shell.reload = Some(PendingReload {
            started,
            generation,
            restore,
            cancel: cancel.clone(),
        });
        spawn_load(
            self.load_options.clone(),
            self.shell.graph_revisions(),
            self.shell.folded_merges.clone(),
            Some(Arc::clone(self.repository)),
            generation,
            cancel,
            self.ec.sender(),
        );
    }

    // The app to make again on the repository reloaded, see `start_reload`; None for the result of
    // a reload asked for before the latest, or one failing, which keeps the repository as it was.
    fn land_reload(
        &mut self,
        generation: u64,
        result: std::result::Result<Box<Reloaded>, ReloadFailed>,
    ) -> Option<Ret> {
        let Some(pending) = self
            .shell
            .reload
            .take_if(|pending| pending.generation == generation)
        else {
            drop_elsewhere(result);
            return None;
        };
        let Reloaded { loaded, layout } = match result {
            Ok(reloaded) => *reloaded,
            Err(failed) => {
                self.notify(Notice::error, failed.error);
                self.shell.refs_snapshot = failed.refs_snapshot;
                return None;
            }
        };
        let repository = match loaded {
            Loaded::Repository(repository) => repository,
            // a ref the graph showed is gone, all of them are shown again
            Loaded::RefsGone(repository) => {
                self.shell.reset_graph_filter();
                repository
            }
        };
        let mut context = match pending.restore {
            Restore::Current(asked) => self.view.refresh_context().unwrap_or(*asked),
            Restore::Given(context) => *context,
        };
        // the graph is drawn with the merges folded now, which show the commit to reveal: the
        // graph laid out for it, of the repository before, no longer lands; it may not be loaded
        // still, with `--max-count`
        let reveal = self.shell.reveal.take();
        if let Some(commit) = reveal.filter(|commit| repository.commit(commit).is_some()) {
            context.list_context_mut().select = Reselect::Commit(commit);
        }
        // drawn over the last frame, like after folding a merge
        let images = self
            .take_list_state()
            .map(CommitListState::into_graph_images);
        Some(Ret::Reload {
            context: Box::new(context),
            repository: Box::new(repository),
            layout: Box::new(layout),
            images,
        })
    }

    // Whether a reload runs in the background, see `start_reload`.
    #[cfg(test)]
    pub fn is_reloading(&self) -> bool {
        self.shell.reload.is_some()
    }

    // Reloads the local changes, made outside the app too: the page showing them, else their
    // count in the page bar.
    fn reload_files(&mut self, files: FilesSnapshot) {
        match &mut self.view {
            View::LocalChanges(view) => {
                if view.reload_files(files) {
                    self.ctx.layout.borrow_mut().clear_hits();
                }
            }
            _ => {
                self.repository.set_local_changes(files);
            }
        }
    }

    // Shows the local changes page with the last commit being amended.
    fn amend_on_local_changes(&mut self) {
        self.show_local_changes_page();
        self.blur_sidebar();
        if let View::LocalChanges(view) = &mut self.view {
            if let Err(err) = view.start_amend() {
                self.ec.send(AppEvent::NotifyError(err));
            }
        }
    }

    // Shows the changes from the base to the target of `compare` in the details.
    fn open_compare(&mut self, compare: Compare) {
        if !matches!(self.view, View::List(_) | View::Detail(_)) {
            return;
        }
        let resolved = self
            .repository
            .resolve(&compare.base.git_name())
            .zip(self.repository.resolve(&compare.target.git_name()));
        let Some((base, target)) = resolved else {
            // gone meanwhile, like a ref deleted
            self.ec.send(AppEvent::NotifyError(format!(
                "Cannot diff {} and {}, one of them is gone",
                compare.base.shown(),
                compare.target.shown()
            )));
            return;
        };
        // the details show the target, else (left out by --max-count) the selected commit
        let shown = match self.repository.commit(&target) {
            Some(_) => target.clone(),
            None => match self.view.as_list_state() {
                Some(state) => state.selected_commit_hash().clone(),
                None => return,
            },
        };
        let Some(commit_list_state) = self.take_list_state() else {
            return;
        };
        let mut view = View::of_detail(
            commit_list_state,
            shown,
            self.shell.detail_tree_views,
            self.repository,
            self.ctx.clone(),
            self.ec.sender(),
        );
        // comparing before it is shown, see `end_stale_ref_compare`
        if let View::Detail(ref mut view) = view {
            view.start_compare(base, target, compare);
        }
        self.replace_view(view);
    }

    fn init_with_context(&mut self, context: RefreshViewContext) {
        if let View::List(ref mut view) = self.view {
            view.reset_commit_list_with(context.list_context());
        }
        match context {
            RefreshViewContext::List { .. } => {}
            RefreshViewContext::Detail {
                tab,
                compare,
                focus,
                queries,
                ..
            } => {
                match compare {
                    Some(compare) => self.open_compare(compare),
                    None => self.open_detail(tab),
                }
                self.restore_details(*queries, focus);
            }
            RefreshViewContext::LocalChanges {
                local_changes_context,
                ..
            } => {
                self.shell.parked_local_changes = Some(local_changes_context);
                self.show_local_changes_page();
            }
        }
    }

    // Puts the searches, filters and focus of the details back as they were before the page was
    // reloaded.
    fn restore_details(&mut self, queries: DetailQueries, focus: DetailFocus) {
        if let View::Detail(view) = &mut self.view {
            view.restore_queries(queries);
            view.restore_focus(focus);
        }
    }

    fn clear_status_line(&mut self) {
        self.shell.app_status.status_line = StatusLine::None;
    }

    // Shows `message` in a notice made by `notice`, like `Notice::error`, from now.
    fn notify(&mut self, notice: fn(String, Instant) -> Notice, message: String) {
        push_notice(&mut self.shell.notices, notice(message, (self.ctx.now)()));
    }

    // Asks to open the page of `target` in the browser, choosing between a branch's page and a pull
    // request from it; copies its link right away, but a branch's which.
    fn open_link(&mut self, target: &LinkTarget, action: LinkAction) {
        let services = &self.ctx.core_config.browser.services;
        match browse::links(self.repository, services, target) {
            Ok(mut links) if action == LinkAction::Copy && links.len() == 1 => {
                self.open_url(links.remove(0).url, action)
            }
            Ok(links) => self.open_dialog(Ok(GitDialog::open_link(links, action))),
            Err(err) => self.ec.send(AppEvent::NotifyError(err)),
        }
    }

    // Opens each of `targets` in the browser, or copies all their links, one per line.
    fn handle_links(&self, targets: &[LinkTarget], action: LinkAction) {
        let services = &self.ctx.core_config.browser.services;
        if action == LinkAction::Open {
            // one dialog per target would replace the one before it, so several files open their
            // default link (the first remote's page) right away; one file still chooses the remote
            // and page in a dialog
            for target in targets {
                match browse::links(self.repository, services, target) {
                    Ok(links) => {
                        if let Some(link) = links.into_iter().next() {
                            self.open_url(link.url, action);
                        }
                    }
                    Err(err) => {
                        self.ec.send(AppEvent::NotifyError(err));
                        return;
                    }
                }
            }
            return;
        }
        let mut urls = Vec::new();
        for target in targets {
            match browse::links(self.repository, services, target) {
                Ok(links) => urls.extend(links.into_iter().map(|link| link.url)),
                Err(err) => {
                    self.ec.send(AppEvent::NotifyError(err));
                    return;
                }
            }
        }
        if !urls.is_empty() {
            self.ec.send(AppEvent::copy("Links", urls.join("\n")));
        }
    }

    // Opens `url` in the browser, or copies it.
    fn open_url(&self, url: String, action: LinkAction) {
        let event = match action {
            LinkAction::Copy => AppEvent::copy("Link", url),
            LinkAction::Open => AppEvent::outcome(match open::that_detached(&url) {
                Ok(()) => Ok(format!("Opened {url}")),
                Err(err) => Err(format!("Failed to open {url}: {err}")),
            }),
        };
        self.ec.send(event);
    }

    fn copy_to_clipboard(&self, name: String, value: String) {
        let copied = copy_to_clipboard(value, &self.ctx.core_config.external.clipboard);
        let done = copied.map(|_| format!("Copied {name} to clipboard successfully"));
        self.ec.send(AppEvent::outcome(done));
    }
}

fn fetch_all_task() -> GitTask {
    GitTask::new(
        GitCommand::Fetch,
        &["--all"],
        "Fetching all remotes".into(),
        "Fetched all remotes".into(),
    )
}

// Redraws the spinner in the status bar on each tick, until the sender returned is dropped.
fn spin(tx: Sender) -> std::sync::mpsc::Sender<()> {
    let (spinning, ticking) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        while ticking.recv_timeout(SPINNER_RATE) == Err(RecvTimeoutError::Timeout) {
            // the app may have quit meanwhile
            if !tx.try_send(AppEvent::SpinnerTick) {
                break;
            }
        }
    });
    spinning
}

#[cfg(test)]
#[path = "tests/app.rs"]
mod app_tests;

#[cfg(test)]
mod tests {
    use ratatui::{backend::TestBackend, buffer::Buffer};
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(1)]
    #[case(2)]
    fn test_fullscreen_repaint_writes_over_what_was_not_drawn(#[case] frames_before: usize) {
        let mut terminal = Terminal::new(TestBackend::new(5, 1)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>| {
            terminal
                .draw(|frame| frame.render_widget(Paragraph::new("he lo"), frame.area()))
                .unwrap();
        };
        for _ in 0..frames_before {
            draw(&mut terminal);
        }
        // printed on the screen by something else where the frame has a blank, which drawing the same
        // frame leaves
        let junk = ratatui::buffer::Cell::new("x");
        terminal
            .backend_mut()
            .draw([(2, 0, &junk)].into_iter())
            .unwrap();

        repaint_fullscreen(&mut terminal);
        // not blank meanwhile
        assert_eq!(terminal.backend().buffer(), &Buffer::with_lines(["hexlo"]));
        for _ in 0..2 {
            draw(&mut terminal);
            assert_eq!(terminal.backend().buffer(), &Buffer::with_lines(["he lo"]));
        }
    }
}
