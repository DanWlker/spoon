use std::{borrow::Cow, ops::RangeInclusive, rc::Rc, sync::Arc};

use ratatui::{
    crossterm::event::KeyEvent,
    layout::{Constraint, Layout, Rect},
    Frame,
};

use crate::path_tree::FileTreeRow;
use crate::widget::tree_query::Toward;
use crate::{
    background::{drop_elsewhere, Cancel, Job, Loads},
    browse::{LinkAction, LinkTarget},
    context::AppContext,
    event::{AppEvent, Sender},
    git::{Commit, CommitChanges, CommitHash, FileChange, Repository},
    graph_commands::{dialog_commit, Compare},
    keybind::{Scope, UserEvent},
    keys::{Availability, KeyList, Keys},
    layout::{fit_size, Closes, Direction, Edge, Panel, RowMap, Target, ZoomPanel},
    pointer::OnPicks,
    ref_commands::lone_stash,
    search::{SearchKind, SearchOutcome},
    view::{
        apply_selection, commit_branches, commit_event, copy_hashes, copy_paths, copy_selection,
        copy_tree_paths, edit_files, file_link, go_to_relative, graph_availability,
        handle_search_event, poll_commit_search, query_or_search_status, register_apply_key,
        register_commit_link_keys, register_commit_list_keys, register_file_text_keys,
        searching_waits, type_commit_search, CopyForm, ListFacts, ListRefreshViewContext,
        RefreshViewContext,
    },
    widget::diff_pane::register_diff_keys,
    widget::tree_query::{type_query, typing_keys},
    widget::{
        commit_detail::CommitDetail,
        commit_list::{
            commit_list_inner_height, render_commit_list_panel, CommitInfo, CommitListState,
        },
        commit_tabs::{
            changes_side_area, render_changes_tab, render_compare_title, render_files_tab,
            render_tab_titles, CommitChangesState, CommitFiles, CommitFilesState, DetailTab,
        },
        diff::{Step, CONVERTED_DIFF},
        file_tree::{Entry, FileTreeState, TreeView},
        git_dialog::GitDialog,
        style::{loading_note, panel_block, picked_note, render_close_button, ScrollState},
        tree_query::{QueryKind, SearchDirection, TreeQuery},
    },
};

// What has the focus in the view: the scope of the keys, where alt and the arrow keys go and the
// panels highlighted follow from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailFocus {
    // the commit list above the details, moving the selection shows the details of each commit
    List,
    // the info tab
    Info,
    // the files of the changes or files tab
    Files,
    // the diff or preview beside the files
    Pane,
    // the commits of a submodule, in place of its diff
    Submodule,
}

// How the changes and the files tab show their files, which the app keeps for when the details
// open again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeViews {
    pub changes: TreeView,
    pub files: TreeView,
}

// Calls `method` on the state of the tab shown, the changes' or the files', which both have it;
// `default` on the info tab.
macro_rules! on_tab {
    ($view:expr_2021, $method:ident($($arg:expr_2021),*), $default:expr_2021) => {
        match $view.tab {
            DetailTab::Info => $default,
            DetailTab::Changes => $view.changes_state.$method($($arg),*),
            DetailTab::Files => $view.files_state.$method($($arg),*),
        }
    };
}

// The search of the pane beside the files and the filters of the changes and files tabs, kept
// across a refresh and while the local changes page shows; the tabs' own queries only type their
// filters, see `handle_query_event`.
#[derive(Debug, Default, Clone)]
pub struct DetailQueries {
    pub pane: TreeQuery,
    // the filters of the changes and the files, which their trees keep
    pub changes_filter: Option<String>,
    pub files_filter: Option<String>,
}

// Two commits compared: only their changes are shown, under the comparison's title; or set aside,
// with them, while the details of a commit in it are shown.
#[derive(Debug, Default)]
enum Comparing<'a> {
    #[default]
    No,
    Shown(Compare),
    Parked(Compare, Box<CommitChangesState<'a>>),
}

// What the details load on another thread: the changes of the commit shown, and for a comparison
// those between the two commits too.
#[derive(Debug)]
enum Load {
    Commit(CommitHash),
    Compare {
        shown: CommitHash,
        base: CommitHash,
        target: CommitHash,
    },
}

impl Load {
    fn shown(&self) -> &CommitHash {
        match self {
            Load::Commit(shown) | Load::Compare { shown, .. } => shown,
        }
    }
}

// What `Load` loaded, the trees of its files made there too, see `CommitFiles`.
#[derive(Debug)]
struct Loaded {
    changes: CommitChanges,
    files: CommitFiles,
    // those of the comparison
    compared: Option<CommitFiles>,
}

// How far the details of the commit selected, or of a comparison, are loaded. `focus` is put back
// once they are, see `restore_focus`; moving to another commit drops it.
#[derive(Debug)]
enum Loading {
    Done,
    // once drawn or used, see `load_selected`: the commit opened or moved to, or a comparison
    Waiting {
        load: Load,
        focus: Option<DetailFocus>,
    },
    // on another thread, the details saying so meanwhile, see `load_selected_in_background`
    Started {
        load: Load,
        job: Job<Loaded>,
        focus: Option<DetailFocus>,
    },
}

#[derive(Debug)]
pub struct DetailView<'a> {
    commit_list_state: CommitListState<'a>,
    commit_detail_state: ScrollState,
    tab: DetailTab,
    changes_state: CommitChangesState<'a>,
    files_state: CommitFilesState<'a>,
    // kept while moving between commits
    changes_query: TreeQuery,
    files_query: TreeQuery,
    // searching the diff of the changes tab, or the preview of the files tab, while it has the focus
    pane_query: TreeQuery,

    commit: &'a Commit,
    changes: Arc<[FileChange]>,
    compare: Comparing<'a>,
    // the commit list above has the focus (1), moving the selection shows the details of each commit
    list_focused: bool,
    loading: Loading,
    repository: &'a Repository,

    ctx: Rc<AppContext>,
    tx: Sender,
}

// What the keys act on: the details of the commit for all but those moving to another commit,
// which leave what it shows to load once drawn, see `update_layout`; the files of the files tab
// too; the diff or preview for the keys on it, see `needs_pane`.
impl Loads for DetailView<'_> {
    fn acts_on_loading(&self, event: UserEvent) -> bool {
        let pane = on_tab!(self, loading_since(), None);
        // not loaded yet counts too: a key moving the commit or the tab leaves them to load once
        // drawn, see `update_layout`, which a key acting before that waits for
        let tree = self.tab == DetailTab::Files && !self.files_state.is_tree_loaded();
        let commit = !self.moves_commit(event);
        let details = !matches!(self.loading, Loading::Done);
        let search = self.list_focused && searching_waits(self.as_list_state(), event);
        (commit && (details || tree)) || (self.needs_pane(event) && pane.is_some()) || search
    }

    // Also loads them when the selection moved since, as a key moving it leaves them to load.
    fn load_for(&mut self, event: UserEvent) {
        if self.list_focused && searching_waits(self.as_list_state(), event) {
            self.as_mut_list_state().finish_search();
        }
        if self.moves_commit(event) {
            return;
        }
        self.load_selected();
        match self.tab {
            DetailTab::Info => {}
            DetailTab::Changes if self.needs_pane(event) => self.changes_state.ensure_loaded(),
            DetailTab::Changes => {}
            DetailTab::Files if self.needs_pane(event) => self.files_state.ensure_loaded(),
            DetailTab::Files => self.files_state.ensure_tree(),
        }
    }
}

impl<'a> DetailView<'a> {
    // The details of the commit `shown`, whose changes load on another thread once drawn.
    pub fn new(
        commit_list_state: CommitListState<'a>,
        shown: CommitHash,
        views: TreeViews,
        repository: &'a Repository,
        ctx: Rc<AppContext>,
        tx: Sender,
    ) -> DetailView<'a> {
        let commit = repository
            .commit(&shown)
            .expect("the details open on a commit of the repository");
        DetailView {
            commit_list_state,
            commit_detail_state: ScrollState::default(),
            tab: DetailTab::default(),
            changes_state: CommitChangesState::with_files(
                repository,
                ctx.clone(),
                tx.clone(),
                None,
                shown.clone(),
                CommitFiles::none(views.changes),
            ),
            files_state: CommitFilesState::new(repository, commit, views.files, tx.clone()),
            changes_query: TreeQuery::default(),
            files_query: TreeQuery::default(),
            pane_query: TreeQuery::default(),
            commit,
            changes: Arc::default(),
            compare: Comparing::No,
            list_focused: false,
            loading: Loading::Waiting {
                load: Load::Commit(shown),
                focus: None,
            },
            repository,
            ctx,
            tx,
        }
    }

    // The searches and filters applied, not the one being typed.
    pub fn queries(&self) -> DetailQueries {
        DetailQueries {
            pane: self.pane_query.applied(),
            changes_filter: self.changes_state.filter().map(String::from),
            files_filter: self.files_state.filter().map(String::from),
        }
    }

    // Puts back the searches and filters of `queries`.
    pub fn restore_queries(&mut self, queries: DetailQueries) {
        self.pane_query = queries.pane;
        let options = self.ctx.search_options.get();
        if let Some(filter) = queries.changes_filter {
            (self.changes_state).update_tree(|t| t.set_filter(Some(&filter), options));
        }
        if let Some(filter) = queries.files_filter {
            self.files_state.set_filter(Some(&filter), options);
        }
    }

    // Puts `changes` in place of the changes shown, filtered alike; returns those before.
    fn swap_changes(&mut self, mut changes: CommitChangesState<'a>) -> CommitChangesState<'a> {
        if let Some(filter) = self.changes_state.filter() {
            let options = self.ctx.search_options.get();
            changes.update_tree(|t| t.set_filter(Some(filter), options));
        }
        std::mem::replace(&mut self.changes_state, changes)
    }

    // The filter of the files of the tab shown.
    fn tab_filter(&self) -> Option<&str> {
        on_tab!(self, filter(), None)
    }

    // How the changes and files tabs show their files, as a tree or a list.
    pub fn tree_views(&self) -> TreeViews {
        TreeViews {
            changes: self.changes_state.tree_view(),
            files: self.files_state.tree_view(),
        }
    }

    // Shows the changes from `base` to `target` instead of the selected commit.
    // Loads on another thread once drawn, with the commit shown, see `Load`.
    pub fn start_compare(&mut self, base: CommitHash, target: CommitHash, compare: Compare) {
        let view = self.changes_state.tree_view();
        let changes = CommitChangesState::with_files(
            self.repository,
            self.ctx.clone(),
            self.tx.clone(),
            Some(base.clone()),
            target.clone(),
            CommitFiles::none(view),
        );
        self.swap_changes(changes).free_elsewhere();
        let shown = self.commit.commit_hash.clone();
        let load = Load::Compare {
            shown,
            base,
            target,
        };
        self.loading = Loading::Waiting { load, focus: None };
        self.compare = Comparing::Shown(compare);
        self.show_tab(DetailTab::Changes);
    }

    pub fn clear_picks(&mut self) {
        self.as_mut_list_state().clear_picks();
    }

    // The keys of the details and the commit list over them, see `Keys`.
    pub fn register_keys(k: &mut Keys<Self>) {
        use DetailFocus::*;
        use UserEvent::*;
        let on = |focus: DetailFocus| move |v: &Self| v.focus() == focus;
        let files = on(Files);
        let pane = on(Pane);
        // the diff, the preview or the submodule beside the files, which esc leaves first
        let beside = |v: &Self| matches!(v.focus(), Pane | Submodule);
        let tab = |tab: DetailTab| move |v: &Self| v.tab == tab;
        // a row of the files, which a commit without changes has none of
        let entry = move |v: &Self| files(v) && v.selected_row().is_some();
        // a file or directory, not the root row standing for all of them
        let path = |v: &Self| v.selected_row().and_then(FileTreeRow::entry).is_some();
        // or a filter hiding all of them, to change
        let queried = move |v: &Self| files(v) && v.tab_filter().is_some();

        // the commit list: back to the diff of two commits, closing it, or the list's own keys; with
        // none picked, after the search, see `handle_event`
        let search_first = |v: &Self| {
            let state = v.as_list_state();
            v.list_focused && state.search_applied() && state.picked_commit_hashes().is_empty()
        };
        k.add(
            &[Cancel],
            "back to diff",
            "Back to the diff of the two commits",
        )
        .when(move |v| v.compare_parked() && !beside(v) && !search_first(v));
        // before closing the diff, as without it
        k.add(
            &[Cancel],
            "show all",
            "Show all the commits again after showing a branch's only",
        )
        .when(move |v| {
            v.list_focused
                && v.is_comparing()
                && !v.compare_parked()
                && v.as_list_state().is_branch_only()
                && !search_first(v)
        });
        k.add(&[Cancel], "close diff", "Close the diff of the two commits")
            .when(move |v| {
                v.is_comparing()
                    && !v.compare_parked()
                    && !beside(v)
                    && !(v.list_focused && v.as_list_state().is_branch_only())
                    && !search_first(v)
            });
        // the help lists them under the commit list
        if k.view().is_some() {
            register_commit_list_keys(
                k,
                |v| ListFacts::of(v.as_list_state(), v.repository),
                |v| commit_branches(v.as_list_state(), v.repository),
                |v, event| match event {
                    _ if !v.list_focused => Availability::Off,
                    // no other diff until this one is closed, which clears the picks too
                    ToggleSelect | Diff | ThisBranchOnly if v.is_comparing() => Availability::Warns,
                    // showing all the commits again keeps the picked ones
                    ActiveBranchOnly if v.is_comparing() && !v.as_list_state().is_branch_only() => {
                        Availability::Warns
                    }
                    Cancel if v.is_comparing() => Availability::Off,
                    _ => graph_availability(v.as_list_state(), v.repository, event),
                },
            );
        }

        // the tabs
        k.add(
            &[Confirm],
            "select hunks",
            "Select the hunks of the diff, then their lines",
        )
        .when(|v| entry(v) && tab(DetailTab::Changes)(v))
        .moves(|v| !v.changes_state.shows_submodule())
        .short(|v| match v.changes_state.shows_submodule() {
            true => "submodule".into(),
            false => "select hunks".into(),
        });
        k.add(
            &[Confirm],
            "select lines",
            "Select the lines of the preview",
        )
        .when(|v| entry(v) && tab(DetailTab::Files)(v))
        .moves(|_| true);
        // the main action in the diff, and its own keys
        fn diff<'v>(v: &'v DetailView<'_>) -> Option<&'v crate::widget::diff_pane::DiffPane> {
            let diff = v.focus() == Pane && v.tab == DetailTab::Changes;
            diff.then_some(&v.changes_state.pane)
        }
        register_apply_key(k, diff);
        register_diff_keys(k, diff, |v| v.ctx.diff_options.get().context);
        k.quiet(&[Confirm], "Close the details").when(on(Info));
        k.add(
            &[ShortCopy],
            "copy line",
            "Copy the selected line of the preview",
        )
        .when(|v| pane(v) && tab(DetailTab::Files)(v))
        .short(|v| {
            if v.files_state.has_selection() {
                "copy lines"
            } else {
                "copy line"
            }
            .into()
        });
        k.add(
            &[ToggleSelect],
            "select lines",
            "Select the lines of the preview from the first to the selected one",
        )
        .when(|v| pane(v) && tab(DetailTab::Files)(v))
        .short(|v| {
            if v.files_state.is_visual() {
                "end select"
            } else {
                "select lines"
            }
            .into()
        });
        k.add(
            &[ToggleSelect],
            "select",
            "Select the files from the first to the selected one",
        )
        .when(entry)
        .short(|v| {
            if v.tree_is_visual() {
                "end select"
            } else {
                "select"
            }
            .into()
        });
        // either picks are cleared before the details close, see `handle_event`
        let picks =
            |v: &Self| v.has_tree_picks() || !v.as_list_state().picked_commit_hashes().is_empty();
        let closes = move |v: &Self| !v.list_focused && !beside(v) && !v.is_comparing();
        k.add(
            &[Cancel],
            "clear picks",
            "Clear the picked commits, then the picked files, then the filter, then close the details",
        )
        .when(move |v| closes(v) && picks(v));
        k.add(
            &[Cancel],
            "close",
            "Clear the picked commits, then the picked files, then the filter, then close the details",
        )
        .when(move |v| closes(v) && !picks(v));
        k.add(
            &[Cancel],
            "back",
            "Back from the diff, preview or submodule to the files",
        )
        .when(beside);
        k.add(&[NextTab, PreviousTab], "tab", "Show the next/previous tab")
            .when(|v| !v.list_focused && !v.shows_compare());
        register_commit_link_keys(k, on(Info), on(Info));
        k.add(
            &[ResetFile],
            "reset files",
            "Reset the selected files to the commit or before it",
        )
        .when(|v| v.resets_files());
        k.add(&[Search], "filter", "Filter the files")
            .when(|v| entry(v) || queried(v));
        k.add(&[Search], "search", "Search the diff or preview")
            .when(pane);
        k.add(
            &[ShortCopy],
            "copy path",
            "Copy the paths of the picked files, or of the selected one, from the top of the repository",
        )
        .when(entry);
        k.add(
            &[FullCopy],
            "copy full path",
            "Copy the absolute paths of the picked files, or of the selected one",
        )
        .when(entry);
        k.add(
            &[Ignore],
            "ignore",
            "Add the picked files and directories, or the selected one, to .gitignore",
        )
        // the picks, wherever the cursor is, like on the root row
        .when(move |v| files(v) && (path(v) || v.has_tree_picks()));
        k.add(
            &[OpenInBrowser],
            "open in browser",
            "Open the picked files, or the selected one, at the commit on the web host",
        )
        .when(move |v| files(v) && !v.tree_files().is_empty());
        k.add(
            &[CopyLink],
            "copy link",
            "Copy the links of the picked files, or of the selected one, at the commit",
        )
        .when(move |v| files(v) && !v.tree_files().is_empty());
        register_file_text_keys(k, |v| v.pane_file().is_some(), |_| true);
        k.add(
            &[Blame],
            "blame",
            "Blame the selected file, from the selected line",
        )
        .when(|v| v.action_file().is_some());
        k.add(
            &[Timeline],
            "timeline",
            "Show the commits changing the selected file, or the files of the folder",
        )
        .when(|v| v.timeline_path().is_some());
        k.add(
            &[Edit],
            "edit",
            "Open the picked files, or the selected one, in $VISUAL or $EDITOR; from the diff or preview, its file at the selected lines",
        )
        .when(|v| !v.editable_files().is_empty());
        k.quiet(&[GoToNext, GoToPrevious], "Go to the next/previous match")
            .when(pane);
        k.quiet(
            &[NavigateDown, NavigateUp, GoToTop, GoToBottom],
            "Move or scroll down/up, to the top/bottom",
        )
        .when(|v| !v.list_focused);
        k.quiet(
            &[NavigateRight, NavigateLeft],
            "Expand/collapse the directory",
        )
        .when(entry);
        k.add(
            &[ToggleTreeView],
            "tree/list",
            "Show the files in their folders, or as a list of their paths",
        )
        .when(files);
        k.quiet(
            &[
                PageDown,
                PageUp,
                HalfPageDown,
                HalfPageUp,
                ScrollDown,
                ScrollUp,
            ],
            "Scroll the info, diff or preview; move the files a page or a line at a time",
        )
        .when(|v| !v.list_focused);
        k.quiet(&[SelectDown, SelectUp], "Select the older/newer commit")
            .when(|v| on(Info)(v) || files(v));
        k.quiet(&[FocusPanel(2)], "Focus the commit list")
            .when(|v| !v.list_focused);
        k.quiet(&[FocusPanel(3)], "Focus the details")
            .when(|v| v.list_focused);
    }

    pub fn keys(&self) -> KeyList {
        if self.is_typing_query() {
            return typing_keys(self.ctx.search_options.get(), self.query_kind());
        }
        if self.list_focused && self.as_list_state().is_typing_search() {
            return typing_keys(self.ctx.search_options.get(), SearchKind::Commits);
        }
        let mut keys = Keys::of(self);
        Self::register_keys(&mut keys);
        keys.list()
    }

    // Moves the focus to the panel that way: the commit list above the details, the diff or
    // preview beside the files. Returns false when there is none.
    pub fn move_focus(&mut self, direction: Direction) -> bool {
        use DetailFocus::*;
        match (direction, self.focus(), self.tab) {
            (Direction::Up, Info | Files | Pane | Submodule, _) => self.focus_list(),
            (Direction::Down, List, _) => self.show_tab(self.tab),
            // into the diff or preview beside the files, and back
            (Direction::Right, Files, DetailTab::Changes) => return self.changes_state.enter(),
            (Direction::Right, Files, DetailTab::Files) => return self.files_state.enter(),
            (Direction::Left, Pane, DetailTab::Changes) => return self.changes_state.pane.back(),
            (Direction::Left, Pane, DetailTab::Files) => return self.files_state.back(),
            (Direction::Left, Submodule, _) => self.changes_state.leave(),
            _ => return false,
        }
        true
    }

    pub fn focus(&self) -> DetailFocus {
        let pane = match self.tab {
            _ if self.list_focused => return DetailFocus::List,
            DetailTab::Info => return DetailFocus::Info,
            DetailTab::Changes if self.changes_state.is_submodule_focused() => {
                return DetailFocus::Submodule
            }
            DetailTab::Changes => self.changes_state.pane.is_focused(),
            DetailTab::Files => self.files_state.is_preview_focused(),
        };
        if pane {
            DetailFocus::Pane
        } else {
            DetailFocus::Files
        }
    }

    pub fn focus_list(&mut self) {
        self.list_focused = true;
    }

    // Clears the picks but in the panel of `target`, see `App::clear_picks_off`.
    pub fn clear_picks_off(&mut self, target: Option<Target>) {
        if target != Some(Target::Commits) {
            self.as_mut_list_state().clear_picks();
        }
        self.changes_state.clear_picks_off(target);
        self.files_state.clear_picks_off(target);
    }

    // Focuses the panel the mouse points at, see `View::point`.
    pub fn point(&mut self, target: Target, row: Option<usize>, picks: OnPicks) -> bool {
        match target {
            Target::Commits => {
                self.list_focused = true;
                let before = self.as_list_state().selected_commit_hash().clone();
                self.as_mut_list_state().point(row, picks);
                if *self.as_list_state().selected_commit_hash() != before {
                    self.update_selected_commit();
                }
                true
            }
            Target::DetailTab(tab) => {
                self.show_tab(tab);
                true
            }
            Target::Info => {
                self.list_focused = false;
                true
            }
            Target::DetailFiles => {
                self.list_focused = false;
                if row.is_none() {
                    self.changes_state.leave();
                    self.files_state.back();
                }
                on_tab!(self, point(row, picks), {});
                true
            }
            Target::DetailPane => {
                self.list_focused = false;
                match self.tab {
                    // a click on the diff loading does nothing
                    DetailTab::Changes => self.changes_state.pane.point(row, picks),
                    DetailTab::Files => self.files_state.point_preview(row, picks),
                    DetailTab::Info => {}
                }
                true
            }
            Target::Submodule => {
                self.list_focused = false;
                self.changes_state.enter();
                true
            }
            _ => false,
        }
    }

    pub fn is_visual(&self) -> bool {
        match (self.focus(), self.tab) {
            (DetailFocus::List, _) => self.as_list_state().is_visual(),
            (DetailFocus::Files, DetailTab::Changes) => self.changes_state.is_tree_visual(),
            (DetailFocus::Files, DetailTab::Files) => self.files_state.is_tree_visual(),
            (DetailFocus::Pane, DetailTab::Changes) => self.changes_state.pane.is_visual(),
            (DetailFocus::Pane, DetailTab::Files) => self.files_state.is_visual(),
            _ => false,
        }
    }

    // Puts the focus back where it was before the page was reloaded: on the commit list, in the
    // diff or preview, or on the files, where the tab leaves it.
    pub fn restore_focus(&mut self, focus: DetailFocus) {
        if let Loading::Waiting { focus: kept, .. } | Loading::Started { focus: kept, .. } =
            &mut self.loading
        {
            *kept = Some(focus);
            return;
        }
        match focus {
            DetailFocus::List => self.focus_list(),
            DetailFocus::Pane | DetailFocus::Submodule => match self.tab {
                // entered once loaded in the background
                DetailTab::Changes => {
                    self.changes_state.ensure_loaded_in_background();
                    self.changes_state.enter();
                }
                // entered once loaded in the background
                DetailTab::Files => {
                    self.files_state.ensure_loaded_in_background();
                    self.files_state.enter();
                }
                DetailTab::Info => {}
            },
            DetailFocus::Info | DetailFocus::Files => {}
        }
    }

    // The scope of the keys: the commit list, the diff or preview beside the files, or the rest
    // of the details.
    pub fn scope(&self) -> Scope {
        match self.focus() {
            DetailFocus::List => Scope::CommitList,
            DetailFocus::Pane | DetailFocus::Submodule => Scope::DetailsPane,
            DetailFocus::Info | DetailFocus::Files => Scope::Details,
        }
    }

    // Whether the files of the changes or files tab have the focus, with the diff or preview
    // beside them.
    pub fn shows_tree(&self) -> bool {
        matches!(
            self.focus(),
            DetailFocus::Files | DetailFocus::Pane | DetailFocus::Submodule
        )
    }

    // Whether two commits are compared, also while the details of a commit in the comparison
    // are shown over it.
    pub fn is_comparing(&self) -> bool {
        !matches!(self.compare, Comparing::No)
    }

    // The files changed in the changes tab, or in the comparison.
    #[cfg(test)]
    pub fn changed_paths(&self) -> Vec<&str> {
        self.changes_state.paths()
    }

    // The path selected in the file tree of the tab, for the tests.
    #[cfg(test)]
    pub fn selected_path(&self) -> Option<String> {
        self.selected_row().map(|row| row.path.to_string())
    }

    // Whether the comparison is shown.
    fn shows_compare(&self) -> bool {
        matches!(self.compare, Comparing::Shown(_))
    }

    // Whether the comparison is set aside for the details of a commit in it.
    pub fn compare_parked(&self) -> bool {
        matches!(self.compare, Comparing::Parked(..))
    }

    // Shows the details of the selected commit over the comparison, which comes back with Esc.
    fn park_compare(&mut self) {
        let compare = match std::mem::take(&mut self.compare) {
            Comparing::Shown(compare) => compare,
            other => return self.compare = other,
        };
        let view = self.changes_state.tree_view();
        let changes = self.swap_changes(CommitChangesState::with_files(
            self.repository,
            self.ctx.clone(),
            self.tx.clone(),
            None,
            self.commit.commit_hash.clone(),
            CommitFiles::none(view),
        ));
        self.compare = Comparing::Parked(compare, Box::new(changes));
        self.update_selected_commit();
        self.show_tab(DetailTab::Info);
    }

    fn unpark_compare(&mut self) {
        let (compare, changes) = match std::mem::take(&mut self.compare) {
            Comparing::Parked(compare, changes) => (compare, changes),
            other => return self.compare = other,
        };
        self.compare = Comparing::Shown(compare);
        self.swap_changes(*changes).free_elsewhere();
        self.tab = DetailTab::Changes;
        self.list_focused = true;
    }

    pub fn tab(&self) -> DetailTab {
        self.tab
    }

    // Shows the commit of the ref, selected in the refs sidebar.
    pub fn select_commit(&mut self, commit: &CommitHash) -> bool {
        self.list_focused = true;
        if !self.as_mut_list_state().select_commit_hash(commit) {
            return false;
        }
        self.update_selected_commit();
        true
    }

    pub fn select_ref(&mut self, name: &str) {
        let before = self.as_list_state().selected_commit_hash().clone();
        self.as_mut_list_state().select_ref(name);
        if *self.as_list_state().selected_commit_hash() != before {
            self.update_selected_commit();
        }
    }

    pub fn show_tab(&mut self, tab: DetailTab) {
        self.list_focused = false;
        self.tab = tab;
    }

    // Whether `event` moves to another commit, leaving the details of the one selected to load.
    fn moves_commit(&self, event: UserEvent) -> bool {
        matches!(event, UserEvent::SelectDown | UserEvent::SelectUp)
            || (self.list_focused
                && (event.moves_selection()
                    || matches!(event, UserEvent::GoToParent | UserEvent::GoToChild)))
    }

    // Whether `event` acts on the diff, preview or submodule beside the files: on it, moving through
    // it too, or going into it.
    fn needs_pane(&self, event: UserEvent) -> bool {
        let beside = matches!(self.focus(), DetailFocus::Pane | DetailFocus::Submodule);
        let into =
            !self.list_focused && matches!(event, UserEvent::Confirm | UserEvent::FocusRight);
        !self.moves_commit(event) && (beside || into)
    }

    pub fn handle_event(&mut self, event: UserEvent, key: KeyEvent) {
        self.load_before(event);
        // typing a search or filter, keys arrive unmapped, see App::run
        if self.is_typing_query() {
            let (ctx, kind) = (self.ctx.clone(), self.query_kind());
            if let Some(query) = self.query_mut() {
                let change = type_query(&ctx, query, key, kind);
                self.apply_query_change(change);
            }
            self.update_query_status();
            return;
        }
        // searching the commit list works as without the details, which follow the selection
        if self.list_focused {
            let before = self.as_list_state().selected_commit_hash().clone();
            let (ctx, tx) = (self.ctx.clone(), self.tx.clone());
            let state = self.as_mut_list_state();
            // the picked commits are cleared before the search, below
            let picked = !state.picked_commit_hashes().is_empty();
            let handled = if state.is_typing_search() {
                type_commit_search(state, &ctx, &tx, key);
                true
            } else if event == UserEvent::Cancel && picked {
                false
            } else {
                handle_search_event(state, &tx, event)
            };
            if handled {
                if *self.as_list_state().selected_commit_hash() != before {
                    self.update_selected_commit();
                }
                return;
            }
        }
        if let UserEvent::NextTab | UserEvent::PreviousTab = event {
            // the comparison only has changes; the focus stays where it is
            if !self.shows_compare() {
                self.tab = self.tab.cycle(Toward::of(event, UserEvent::NextTab));
            }
            return;
        }
        if let UserEvent::FocusPanel(n) = event {
            match n {
                2 => self.list_focused = true,
                3 => self.show_tab(self.tab),
                _ => {}
            }
            return;
        }
        // read-only: its keys move through it, or leave it
        if self.focus() == DetailFocus::Submodule {
            match event {
                UserEvent::Cancel => self.changes_state.leave(),
                event => self.changes_state.navigate_submodule(event),
            }
            return;
        }
        // the picked commits are cleared before the search, the filter and the details; in the
        // diff or preview, Esc goes back to the files first
        if let UserEvent::Cancel = event {
            // back from the details of a commit to the comparison
            if self.list_focused && self.compare_parked() {
                self.unpark_compare();
                return;
            }
            let picked = !self.as_list_state().picked_commit_hashes().is_empty();
            // after the picks and the search; before the diff of the picked commits closes
            if self.list_focused
                && self.as_list_state().is_branch_only()
                && (self.is_comparing() || !picked)
            {
                self.tx.send(AppEvent::ShowAllCommits);
                return;
            }
            if !self.is_pane_focused() && picked && !self.compare_parked() {
                self.clear_picks();
                // the diff of the picked commits goes with them
                if self.is_comparing() {
                    self.tx.send(AppEvent::CloseDetail);
                }
                return;
            }
            // a comparison ends from the commit list too, showing the whole graph again
            if self.list_focused && self.is_comparing() {
                self.tx.send(AppEvent::CloseDetail);
                return;
            }
        }
        if self.list_focused {
            if self.handle_list_event(event) {
                return;
            }
        } else if event == UserEvent::Cancel && !self.is_pane_focused() && self.clear_tree_picks() {
            // the picked files before the filter, like on every page
            return;
        } else if self.handle_query_event(event) {
            return;
        }

        if event == UserEvent::ResetFile {
            let changes = self.reset_file_changes();
            if !changes.is_empty() {
                let commit = dialog_commit(self.repository, &self.commit.commit_hash);
                let dialog = GitDialog::reset_files(commit, changes);
                self.tx.send(AppEvent::OpenDialog(Box::new(dialog)));
                return;
            }
        }

        // the file selected in the tree: its blame, on the line selected in its diff or preview, or
        // its timeline
        if let (UserEvent::Blame | UserEvent::Timeline, false) = (event, self.list_focused) {
            let path = match event {
                UserEvent::Blame => self.action_file().map(String::from),
                _ => self.timeline_path(),
            };
            let Some(path) = path else {
                return;
            };
            // the selected line belongs to the row under the cursor, not to another picked file
            let line = if self.selected_file() == Some(path.as_str()) {
                match self.tab {
                    DetailTab::Changes => self
                        .changes_state
                        .pane
                        .selected_lines()
                        .map(|lines| *lines.start()),
                    DetailTab::Files => self
                        .files_state
                        .selected_lines()
                        .map(|lines| *lines.start()),
                    DetailTab::Info => None,
                }
            } else {
                None
            };
            let commit = self.commit.commit_hash.clone();
            self.tx.send(match event {
                UserEvent::Blame => AppEvent::OpenBlame {
                    commit,
                    path,
                    line: line.map(|line| line.saturating_sub(1)),
                },
                _ => AppEvent::OpenTimeline { commit, path },
            });
            return;
        }
        // e opens the picked files, or the selected one, as they are in the working tree; from the
        // diff or preview, its file at the first line selected
        if let (UserEvent::Edit, false) = (event, self.list_focused) {
            let files = self.editable_files();
            if files.is_empty() {
                return;
            }
            let files: Vec<&str> = files.iter().map(AsRef::as_ref).collect();
            let line = self.pane_lines().map(|lines| *lines.start());
            self.tx.send(edit_files(self.repository, &files, line));
            return;
        }
        // the diff or preview beside the files gets only its own keys and those of the whole app
        // (see `Scope::DetailsPane`), which go on below
        if self.is_pane_focused() {
            // the file it shows, of the hunk selected in a diff of several
            if event == UserEvent::FullCopy {
                if let Some(file) = self.pane_file() {
                    let paths = [file.as_ref()];
                    self.tx
                        .send(copy_paths(self.repository, paths, CopyForm::Full));
                }
                return;
            }
            self.handle_pane_event(event);
            return;
        }
        // in the file trees, y and Y copy the paths of the selected files
        if !self.list_focused {
            if let UserEvent::ShortCopy | UserEvent::FullCopy = event {
                let form = CopyForm::of(event);
                let picked = on_tab!(self, picked_paths(), vec![]);
                let row = self.selected_row();
                if let Some(copy) = copy_tree_paths(self.repository, &picked, row, form) {
                    self.tx.send(copy);
                    return;
                }
            }
            // o opens the picked files at this commit on the web host, O copies their links
            if let UserEvent::OpenInBrowser | UserEvent::CopyLink = event {
                let paths: Vec<String> = self.tree_files().into_iter().map(String::from).collect();
                match paths.as_slice() {
                    [] => {}
                    [path] => {
                        let link = file_link(event, &self.commit.commit_hash, path, None);
                        self.tx.send(link);
                    }
                    _ => {
                        let targets: Vec<LinkTarget> = paths
                            .into_iter()
                            .map(|path| LinkTarget::File {
                                commit: self.commit.commit_hash.clone(),
                                path,
                                lines: None,
                            })
                            .collect();
                        self.tx.send(AppEvent::Links {
                            targets,
                            action: LinkAction::of(event),
                        });
                    }
                }
                return;
            }
            // i adds the picked files and directories, or the selected one, to .gitignore
            if event == UserEvent::Ignore {
                let entries = on_tab!(self, picked_entries(), vec![]);
                if entries.is_empty() {
                    return;
                }
                // those added before a failure are shown too
                let result = self.repository.ignore_entries(&entries);
                self.tx.send(AppEvent::LocalChangesChanged);
                self.tx.send(AppEvent::outcome(result));
                return;
            }
        }

        let handled = match self.tab {
            _ if self.list_focused => false,
            DetailTab::Info => false,
            DetailTab::Changes => self.handle_changes_event(event),
            DetailTab::Files => self.handle_files_event(event),
        };
        if handled || self.commit_detail_state.handle_event(event) {
            return;
        }

        match event {
            // right away, so the keys after it act on the commit it moves to
            UserEvent::SelectDown => self.select_older_commit(),
            UserEvent::SelectUp => self.select_newer_commit(),
            UserEvent::ShortCopy
            | UserEvent::FullCopy
            | UserEvent::OpenInBrowser
            | UserEvent::CopyLink => {
                if let Some(event) = commit_event(event, &self.commit.commit_hash) {
                    self.tx.send(event);
                }
            }
            UserEvent::Confirm | UserEvent::Cancel if self.compare_parked() => {
                self.unpark_compare();
            }
            UserEvent::Confirm | UserEvent::Cancel => {
                self.tx.send(AppEvent::CloseDetail);
            }
            _ => {}
        }
    }

    pub fn render(&mut self, f: &mut Frame, area: Rect, page_focused: bool) {
        let [list_area, detail_area] = self.split_areas(area);

        let ctx = self.ctx.clone();
        let list_focused = page_focused && self.list_focused;
        if ctx.layout.borrow().shows(ZoomPanel::Commits) {
            render_commit_list_panel(f, list_area, self.as_mut_list_state(), &ctx, list_focused);
        }
        if !ctx.layout.borrow().shows(ZoomPanel::Details) {
            return;
        }

        // one panel for the tabs, the titles go over its top border
        let focused = page_focused && !self.list_focused;
        let block = panel_block(focused, &self.ctx.color_theme);
        let panel_area = detail_area;
        let detail_area = block.inner(panel_area);
        f.render_widget(block, panel_area);
        let frame = match self.tab {
            DetailTab::Info => Target::Info,
            DetailTab::Changes | DetailTab::Files => Target::DetailFiles,
        };
        self.ctx.layout.borrow_mut().frame(frame, panel_area);
        let close = render_close_button(f.buffer_mut(), panel_area, &self.ctx.color_theme);
        if let Some(at) = close {
            let mut layout = self.ctx.layout.borrow_mut();
            layout.record(Target::Close(Closes::Details), at, RowMap::One);
        }
        if ctx.layout.borrow().zoomed.is_none() {
            ctx.layout
                .borrow_mut()
                .place(Panel::Details, panel_area, Edge::Top);
        }

        // the commit shown before stays while the details of the one selected load
        match self.tab {
            DetailTab::Info => {
                // the commit shown before may be folded away
                let line_color = (self.commit_list_state.line_color(&self.commit.commit_hash))
                    .unwrap_or(self.ctx.color_theme.list_subject_fg);
                let refs = self.repository.refs(&self.commit.commit_hash);
                let info = CommitInfo::new(
                    self.commit,
                    refs.iter().collect(),
                    self.repository.branch_tracking(),
                    true,
                    line_color,
                );
                let commit_detail = CommitDetail::new(
                    info,
                    &self.changes,
                    self.repository.head(),
                    focused,
                    self.ctx.clone(),
                );
                f.render_stateful_widget(commit_detail, detail_area, &mut self.commit_detail_state);
                let mut layout = self.ctx.layout.borrow_mut();
                layout.record(Target::Info, detail_area, RowMap::None);
            }
            DetailTab::Changes => {
                let diff_search = self.pane_query.search();
                render_changes_tab(
                    &self.ctx,
                    diff_search,
                    focused,
                    detail_area,
                    f.buffer_mut(),
                    &mut self.changes_state,
                );
            }
            DetailTab::Files => {
                let preview_search = self.pane_query.search();
                render_files_tab(
                    &self.ctx,
                    preview_search,
                    focused,
                    detail_area,
                    f.buffer_mut(),
                    &mut self.files_state,
                );
            }
        }
        let tab = on_tab!(self, loading_since(), None);
        let details = match &self.loading {
            Loading::Started { job, .. } => Some(job.started()),
            Loading::Done | Loading::Waiting { .. } => None,
        };
        let loading = details.into_iter().chain(tab).min();
        let picked = on_tab!(self, picked_count(), 0);
        let whitespace = self.ctx.diff_options.get().whitespace;
        let changes = self.tab == DetailTab::Changes;
        let notes: Vec<String> = (picked_note(picked).into_iter())
            .chain(self.query().and_then(|q| q.indicator(self.tab_filter())))
            .chain(whitespace.note().filter(|_| changes))
            .chain(loading_note(loading))
            .collect();
        // the selected row of a file and a folder of one path, on the changes tab
        let replaced = match self.tab {
            DetailTab::Changes => self.changes_state.replaced_note(),
            DetailTab::Info | DetailTab::Files => None,
        };
        let warnings: Vec<&str> = replaced.iter().map(String::as_str).collect();
        let detail_area = panel_area;
        match &self.compare {
            // the panel 3, like the tabs
            Comparing::Shown(compare) => render_compare_title(
                &format!("[3] {}", compare.title()),
                focused,
                &warnings,
                notes,
                &self.ctx.color_theme,
                detail_area,
                f.buffer_mut(),
            ),
            _ => {
                let titles = render_tab_titles(
                    self.tab,
                    focused,
                    &warnings,
                    notes,
                    &self.ctx.color_theme,
                    detail_area,
                    f.buffer_mut(),
                );
                let mut layout = self.ctx.layout.borrow_mut();
                for (tab, area) in titles {
                    layout.record(Target::DetailTab(tab), area, RowMap::None);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        matches!(self.loading, Loading::Started { .. })
            || self.changes_state.loading_since().is_some()
            || self.changes_state.is_counting()
            || self.files_state.loading_since().is_some()
    }

    // Starts loading the details of the commit selected and what its tab shows on another
    // thread, or shows them once loaded.
    pub fn load_in_background(&mut self) {
        self.load_selected_in_background();
        if let Loading::Done = self.loading {
            on_tab!(self, ensure_loaded_in_background(), {});
        }
    }

    // Starts the search of the commits waiting for typing to settle, for a key acting on them.
    pub fn search_now(&mut self) {
        let tx = self.tx.clone();
        poll_commit_search(self.as_mut_list_state(), &tx, true);
    }

    pub fn update_layout(&mut self, area: Rect) {
        self.load_in_background();
        let tx = self.tx.clone();
        poll_commit_search(self.as_mut_list_state(), &tx, false);
        let [list_area, panel_area] = self.split_areas(area);
        self.as_mut_list_state()
            .update_height(commit_list_inner_height(list_area.height));
        if self.tab == DetailTab::Changes {
            // the submodule panel beside the files is drawn without the details' border; knowing
            // its height before the graph images are prepared keeps it to the rows shown
            let inner = panel_block(false, &self.ctx.color_theme).inner(panel_area);
            let side = changes_side_area(&self.ctx, inner);
            // under the line saying how many commits there are
            self.changes_state
                .set_submodule_height(side.height.saturating_sub(1) as usize);
        }
    }

    pub fn prepare_graph_uploads(&mut self) {
        self.as_mut_list_state().ensure_visible_graph_uploaded();
        self.changes_state.prepare_submodule_uploads();
    }
}

impl<'a> DetailView<'a> {
    // Whether the diff of the changes tab, or the preview of the files tab, has the focus.
    fn is_pane_focused(&self) -> bool {
        self.focus() == DetailFocus::Pane
    }

    // The changes of the files selected in the changes tab of a commit, which `u` resets; none in
    // a comparison, having no commit to reset them before or at.
    fn reset_file_changes(&self) -> Vec<FileChange> {
        if !self.resets_files() {
            return vec![];
        }
        // each change's folders looked up among the picks, not each pick against each change
        let picked = self.changes_state.has_tree_selection();
        let selected = self.selected_file();
        self.changes
            .iter()
            .filter(|change| match picked {
                true => self.changes_state.picks_cover(change.path()),
                false => selected == Some(change.path()),
            })
            .cloned()
            .collect()
    }

    // Whether `u` has files to reset, see `reset_file_changes`, asked on each draw: on the files,
    // not their diff, of a commit, with files picked, each covering a change, or one selected.
    fn resets_files(&self) -> bool {
        self.focus() == DetailFocus::Files
            && self.tab == DetailTab::Changes
            && !self.shows_compare()
            && (self.changes_state.has_tree_selection() || self.selected_file().is_some())
    }

    // The row selected in the file tree of the tab.
    fn selected_row(&self) -> Option<&FileTreeRow> {
        on_tab!(self, selected_row(), None)
    }

    // Clears the files picked in the tree of the tab; returns whether there were any.
    fn clear_tree_picks(&mut self) -> bool {
        if !self.has_tree_picks() {
            return false;
        }
        on_tab!(self, cancel_tree_visual(), {});
        true
    }

    // Whether files are picked in the tree of the tab shown.
    fn has_tree_picks(&self) -> bool {
        on_tab!(self, has_tree_selection(), false)
    }

    // Whether the file tree of the tab is being selected from where the visual selection started.
    fn tree_is_visual(&self) -> bool {
        on_tab!(self, is_tree_visual(), false)
    }

    // The one file the views of a single file work on: the picked file (or the file under a picked
    // directory), else the selected one. None when several files are picked.
    fn action_file(&self) -> Option<&str> {
        if self.list_focused {
            return None;
        }
        on_tab!(self, single_picked_file(), self.selected_file())
    }

    // What the timeline is of: that file, or the selected folder, its path ending with a slash; not
    // the root, whose commits are the graph's.
    fn timeline_path(&self) -> Option<String> {
        if self.list_focused {
            return None;
        }
        let picks = on_tab!(self, picked_count(), 0) > 0;
        let row = on_tab!(self, selected_row(), None);
        match row.filter(|row| row.is_dir() && !row.is_root() && !picks) {
            Some(row) => Some(format!("{}/", row.path)),
            None => self.action_file().map(String::from),
        }
    }

    // The picked files, or the selected one, to open in the editor; from the diff or preview, its
    // file. Like the local changes, a submodule isn't a file to edit.
    fn editable_files(&self) -> Vec<Cow<'_, str>> {
        if self.is_pane_focused() {
            return self
                .pane_file()
                .filter(|path| !self.repository.is_submodule(path))
                .into_iter()
                .collect();
        }
        self.tree_files()
            .into_iter()
            .filter(|path| !self.repository.is_submodule(path))
            .map(Cow::Borrowed)
            .collect()
    }

    // The files among the picked entries of the tree shown, or the selected one: what e, o and
    // y l act on from the files, a folder being none.
    fn tree_files(&self) -> Vec<&str> {
        let entries = match self.list_focused {
            true => vec![],
            false => on_tab!(self, picked_entries(), vec![]),
        };
        entries
            .into_iter()
            .filter_map(|entry| match entry {
                Entry::File(path) => Some(path),
                Entry::Dir(_) | Entry::FileAndDir(_) => None,
            })
            .collect()
    }

    // The file of the diff or preview having the focus, the keys on a file act on: of the hunk
    // selected in a diff of several, else the selected file.
    fn pane_file(&self) -> Option<Cow<'_, str>> {
        if !self.is_pane_focused() {
            return None;
        }
        let hunk = match self.tab {
            DetailTab::Changes => self.changes_state.pane.cursor_file(),
            DetailTab::Files | DetailTab::Info => None,
        };
        hunk.or_else(|| self.selected_file().map(Cow::Borrowed))
    }

    // The lines selected in the diff or preview having the focus, from 1, see `pane_file`.
    fn pane_lines(&self) -> Option<RangeInclusive<usize>> {
        match self.tab {
            _ if !self.is_pane_focused() => None,
            DetailTab::Changes => self.changes_state.pane.selected_lines(),
            DetailTab::Files => self.files_state.selected_lines(),
            DetailTab::Info => None,
        }
    }

    // The path of the selected file, to blame, show the timeline of or reset.
    fn selected_file(&self) -> Option<&str> {
        match self.selected_row()?.entry()? {
            Entry::File(path) => Some(path),
            Entry::Dir(_) | Entry::FileAndDir(_) => None,
        }
    }

    // The keys of the diff or preview having the focus: moving the selection in it, scrolling,
    // copying and applying (the search is handled before); others are ignored.
    fn handle_pane_event(&mut self, event: UserEvent) {
        // o opens the file at this commit on the web host, at the selected lines; O copies the link
        if let UserEvent::OpenInBrowser | UserEvent::CopyLink = event {
            if let Some(file) = self.pane_file() {
                let lines = self.pane_lines();
                let link = file_link(event, &self.commit.commit_hash, &file, lines);
                self.tx.send(link);
            }
            return;
        }
        let step = Step::of(event);
        match self.tab {
            DetailTab::Changes => {
                let state = &mut self.changes_state.pane;
                if let Some(step) = step {
                    state.step(step);
                    return;
                }
                match event {
                    UserEvent::Confirm => {
                        state.enter();
                    }
                    UserEvent::Cancel => {
                        state.back();
                    }
                    UserEvent::ToggleSelect => state.toggle_range(),
                    UserEvent::Select => {
                        if let Some(event) = apply_selection(state) {
                            self.tx.send(event);
                        }
                    }
                    UserEvent::IncreaseDiffContext | UserEvent::DecreaseDiffContext => {
                        self.adjust_diff_context(event)
                    }
                    UserEvent::ToggleTreeView => self.ctx.toggle_diff_layout(),
                    UserEvent::NavigateLeft | UserEvent::NavigateRight => {
                        state.switch_side(event);
                    }
                    UserEvent::ShortCopy => {
                        if let Some(text) = state.selected_text() {
                            self.tx.send(copy_selection(text, state.selected_name()));
                        }
                    }
                    _ => {
                        self.changes_state.pane.scroll(event);
                    }
                }
            }
            DetailTab::Files => {
                let state = &mut self.files_state;
                if let Some(step) = step {
                    state.step(step);
                    return;
                }
                match event {
                    UserEvent::Cancel if state.has_selection() => state.cancel_visual(),
                    UserEvent::Cancel => {
                        state.back();
                    }
                    UserEvent::ToggleSelect => state.toggle_visual(),
                    UserEvent::ShortCopy => {
                        if let Some(text) = state.selected_text() {
                            self.tx.send(copy_selection(text, state.selected_name()));
                        }
                    }
                    _ => {
                        self.handle_files_event(event);
                    }
                }
            }
            DetailTab::Info => {}
        }
    }

    // Shows more or less of the file around the changes, loading the diff again.
    fn adjust_diff_context(&mut self, event: UserEvent) {
        if self.ctx.adjust_diff_context(event) {
            self.reload_diff();
        }
    }

    // Loads the diff again, once the diffs are shown otherwise.
    pub fn reload_diff(&mut self) {
        self.changes_state.reload_diff();
    }

    // Returns whether the event was handled by the files of the changes tab.
    fn handle_changes_event(&mut self, event: UserEvent) -> bool {
        if event == UserEvent::ToggleSelect {
            self.changes_state.toggle_visual();
            return true;
        }
        // into the diff; a directory without one opens or closes
        if event == UserEvent::Confirm && self.changes_state.enter() {
            return true;
        }
        if event == UserEvent::Confirm && self.changes_state.is_converted() {
            self.tx.send(AppEvent::NotifyWarn(CONVERTED_DIFF.into()));
            return true;
        }
        if event == UserEvent::Select {
            return true;
        }
        // the diff gets the scroll keys while it has the focus; from the files they move the
        // files, like the other lists
        if self.changes_state.pane.is_focused() && self.changes_state.pane.scroll(event) {
            return true;
        }
        let state = &mut self.changes_state;
        handle_tree_event(event, |f| state.update_tree(f))
    }

    // Moves in the commit list while it has the focus, showing the details of the selected commit;
    // returns whether the event was handled.
    fn handle_list_event(&mut self, event: UserEvent) -> bool {
        let (comparing, shows_compare) = (self.is_comparing(), self.shows_compare());
        let (tx, repository) = (self.tx.clone(), self.repository);
        let state = self.as_mut_list_state();
        let before = state.selected_commit_hash().clone();
        match event {
            _ if state.handle_navigation(event) => {}
            UserEvent::NavigateLeft | UserEvent::NavigateRight => {
                if let Some(fold) = state.fold_event(event) {
                    tx.send(fold);
                }
                return true;
            }
            UserEvent::ToggleSelect if comparing => {
                let msg = "Close the diff first (esc) to pick other commits".to_string();
                tx.send(AppEvent::NotifyWarn(msg));
                return true;
            }
            UserEvent::ToggleSelect => state.toggle_visual(),
            // on a stash, see `lone_stash`
            UserEvent::Select => {
                if let Some(dialog) = lone_stash(repository, state.selected_commit_hash()) {
                    tx.send(AppEvent::OpenDialog(Box::new(dialog)));
                }
                return true;
            }
            UserEvent::ShortCopy | UserEvent::FullCopy
                if !state.picked_commit_hashes().is_empty() =>
            {
                let picked = state.picked_commit_hashes().to_vec();
                tx.send(copy_hashes(&picked, CopyForm::of(event)));
                return true;
            }
            // the commit selected, as on the commit list, not the one the details show in a
            // comparison
            UserEvent::ShortCopy
            | UserEvent::FullCopy
            | UserEvent::OpenInBrowser
            | UserEvent::CopyLink => {
                if let Some(event) = commit_event(event, state.selected_commit_hash()) {
                    tx.send(event);
                }
                return true;
            }
            UserEvent::GoToParent | UserEvent::GoToChild => {
                if let Some(event) = go_to_relative(state, repository, event) {
                    tx.send(event);
                }
                return true;
            }
            // the details of the selected commit, over the comparison
            UserEvent::Confirm if shows_compare => {
                self.park_compare();
                return true;
            }
            UserEvent::Confirm => {
                // into the details
                self.list_focused = false;
                return true;
            }
            // the details stay open; they are closed from them
            UserEvent::Cancel => return true,
            _ => return false,
        }
        if *self.as_list_state().selected_commit_hash() != before {
            self.update_selected_commit();
        }
        true
    }

    // Returns whether the event was handled by the files tab: the files, or the scroll keys on
    // the preview while it has the focus.
    fn handle_files_event(&mut self, event: UserEvent) -> bool {
        let state = &mut self.files_state;
        let preview_focused = state.is_preview_focused();
        if !preview_focused && event == UserEvent::ToggleSelect {
            state.toggle_tree_visual();
            return true;
        }
        match event {
            // into the preview of a file; a directory opens or closes
            UserEvent::Confirm if !preview_focused && state.enter() => {}
            // the page and line scroll keys scroll the preview while it has the focus
            _ if state.scroll_preview(event) => {}
            _ if preview_focused => return false,
            _ => {
                return handle_tree_event(event, |f| {
                    state.update_tree(f);
                })
            }
        }
        true
    }

    pub fn is_typing_query(&self) -> bool {
        self.query().is_some_and(TreeQuery::is_editing)
    }

    // Typing a search or filter, of a tab or the commit list, which takes every key.
    pub fn is_capturing_keys(&self) -> bool {
        self.is_typing_query() || (self.list_focused && self.as_list_state().is_typing_search())
    }

    // The search and filter of the current tab, which has a file tree.
    fn query(&self) -> Option<&TreeQuery> {
        if self.is_pane_focused() {
            return Some(&self.pane_query);
        }
        match self.tab {
            DetailTab::Info => None,
            DetailTab::Changes => Some(&self.changes_query),
            DetailTab::Files => Some(&self.files_query),
        }
    }

    fn query_mut(&mut self) -> Option<&mut TreeQuery> {
        if self.is_pane_focused() {
            return Some(&mut self.pane_query);
        }
        match self.tab {
            DetailTab::Info => None,
            DetailTab::Changes => Some(&mut self.changes_query),
            DetailTab::Files => Some(&mut self.files_query),
        }
    }

    // Starts, steps through and clears the search and filter; returns whether the event was handled.
    fn handle_query_event(&mut self, event: UserEvent) -> bool {
        // the diff is searched, not filtered
        let in_diff = self.is_pane_focused();
        // where the query starts from, which a search goes from while it is typed
        let from = self.focus_row();
        let applied = self.tab_filter().map(String::from);
        let Some(query) = self.query_mut() else {
            return false;
        };
        match event {
            UserEvent::Search if in_diff => query.start_search(from),
            UserEvent::Search => query.start_filter(applied.as_deref()),
            UserEvent::GoToNext | UserEvent::GoToPrevious => {
                let direction = if event == UserEvent::GoToNext {
                    SearchDirection::Next
                } else {
                    SearchDirection::Previous
                };
                self.search(direction);
                return true;
            }
            // clear the search of the diff or preview, or the filter of the files, before closing
            UserEvent::Cancel if query.clear() => {
                self.search(SearchDirection::Current);
                return true;
            }
            UserEvent::Cancel if !in_diff && applied.is_some() => {
                self.filter_files(None);
                return true;
            }
            _ => return false,
        }
        self.update_query_status();
        true
    }

    fn apply_query_change(&mut self, change: Option<QueryKind>) {
        match change {
            None => {}
            Some(QueryKind::Search) => self.search(SearchDirection::Current),
            // the files are only filtered, see `handle_query_event`
            Some(QueryKind::Filter) => {
                let filter = self.query().and_then(TreeQuery::typed_filter);
                self.filter_files(filter.map(String::from).as_deref());
            }
        }
    }

    // Filters the files of the tab shown with `filter`.
    fn filter_files(&mut self, filter: Option<&str>) {
        let options = self.ctx.search_options.get();
        match self.tab {
            DetailTab::Info => {}
            DetailTab::Changes => {
                (self.changes_state).update_tree(|t| t.set_filter(filter, options))
            }
            DetailTab::Files => self.files_state.set_filter(filter, options),
        }
    }

    fn search(&mut self, direction: SearchDirection) {
        let Some(query) = self.query() else {
            return;
        };
        let Some(search) = query.search().map(String::from) else {
            return;
        };
        let from = query.step_from(self.focus_row());
        let options = self.ctx.search_options.get();
        match (self.tab, self.is_pane_focused()) {
            (DetailTab::Info, _) => {}
            (DetailTab::Changes, true) => {
                self.changes_state
                    .pane
                    .search(&search, from, direction, options);
            }
            (DetailTab::Files, true) => {
                self.files_state
                    .search_preview(&search, from, direction, options);
            }
            (_, false) => {}
        }
        self.update_query_status();
    }

    // How the search of the diff or the preview went, while it has the focus.
    fn search_outcome(&self) -> Option<SearchOutcome> {
        let query = self.query()?.search()?;
        let options = self.ctx.search_options.get();
        match (self.tab, self.is_pane_focused()) {
            (DetailTab::Changes, true) => self.changes_state.search_outcome(query, options),
            (DetailTab::Files, true) => Some(self.files_state.search_outcome(query, options)),
            _ => None,
        }
    }

    // Shows the search or filter being typed in the status line, else how the search went.
    fn update_query_status(&self) {
        // the info tab has no search
        let event = match self.query() {
            Some(query) => query_or_search_status(&self.ctx, query, self.query_kind(), || {
                self.search_outcome()
            }),
            None => AppEvent::ClearStatusLine,
        };
        self.tx.send(event);
    }

    // The selected row of the diff or the preview, from which a search starts; the files are
    // filtered, which goes from no row.
    pub fn focus_row(&self) -> usize {
        match (self.tab, self.is_pane_focused()) {
            (DetailTab::Changes, true) => self.changes_state.pane.selected_row(),
            (DetailTab::Files, true) => self.files_state.preview_selected_row(),
            _ => 0,
        }
    }

    // The diff or preview is searched as text, the file trees by name.
    fn query_kind(&self) -> SearchKind {
        if self.is_pane_focused() {
            SearchKind::Text
        } else {
            SearchKind::Names
        }
    }

    pub fn into_list_state(self) -> CommitListState<'a> {
        self.commit_list_state
    }

    fn as_mut_list_state(&mut self) -> &mut CommitListState<'a> {
        &mut self.commit_list_state
    }

    pub fn as_list_state(&self) -> &CommitListState<'a> {
        &self.commit_list_state
    }

    pub fn drain_pending_graph_uploads(&mut self) -> Vec<String> {
        let mut uploads = self.as_mut_list_state().drain_pending_graph_uploads();
        uploads.extend(self.changes_state.drain_submodule_uploads());
        if let Comparing::Parked(_, changes) = &mut self.compare {
            uploads.extend(changes.drain_submodule_uploads());
        }
        uploads
    }

    pub fn image_clear_area(&self, area: Rect) -> Rect {
        let [_, detail_area] = self.split_areas(area);
        detail_area
    }

    fn split_areas(&self, area: Rect) -> [Rect; 2] {
        let height = self
            .ctx
            .layout
            .borrow()
            .size(Panel::Details, self.ctx.ui_config.detail.height);
        // the commit list keeps a few rows
        let detail_height = fit_size(height, area.height, 3, 4);
        let [list, detail] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(detail_height)]).areas(area);
        let layout = self.ctx.layout.borrow();
        [
            layout.zoom(ZoomPanel::Commits, area, list),
            layout.zoom(ZoomPanel::Details, area, detail),
        ]
    }

    fn select_older_commit(&mut self) {
        self.as_mut_list_state().select_next();
        self.update_selected_commit();
    }

    fn select_newer_commit(&mut self) {
        self.as_mut_list_state().select_prev();
        self.update_selected_commit();
    }

    // The selection of the commit list moved: the details of the commit selected load, see
    // `load_selected`, but over a comparison, which stays.
    fn update_selected_commit(&mut self) {
        if self.shows_compare() {
            // the comparison stays, the selection only moves in the list
            return;
        }
        let selected = self.as_list_state().selected_commit_hash().clone();
        self.loading = Loading::Waiting {
            load: Load::Commit(selected),
            focus: None,
        };
    }

    // Loads the details of the selected commit, when the selection moved since they were.
    // Before a key acts on them, waiting for those loading in the background.
    pub fn load_selected(&mut self) {
        match std::mem::replace(&mut self.loading, Loading::Done) {
            Loading::Done => {}
            Loading::Waiting { load, focus } => {
                let loaded = self.load_work(&load)(&Cancel::default());
                self.show_loaded(load, loaded, focus);
            }
            Loading::Started { load, job, focus } => self.show_loaded(load, job.wait(), focus),
        }
    }

    // Before drawing: starts loading the details of the commit selected now on another thread,
    // the screen keeping up with the keys meanwhile, or shows them once loaded.
    fn load_selected_in_background(&mut self) {
        let (load, job, focus) = match std::mem::replace(&mut self.loading, Loading::Done) {
            Loading::Done => return,
            Loading::Waiting { load, focus } => {
                // stopped once moved past or closed, see `Job::read`
                let job = Job::read(self.tx.clone(), self.load_work(&load));
                (load, job, focus)
            }
            Loading::Started { load, job, focus } => (load, job, focus),
        };
        match job.try_take() {
            Some(loaded) => self.show_loaded(load, loaded, focus),
            None => self.loading = Loading::Started { load, job, focus },
        }
    }

    // What `load` loads, as work to run on another thread.
    fn load_work(&self, load: &Load) -> impl FnOnce(&Cancel) -> Loaded + Send + 'static {
        let changes = self.repository.changes_work(None, load.shown());
        let compared = match load {
            Load::Commit(_) => None,
            Load::Compare { base, target, .. } => {
                Some(self.repository.changes_work(Some(base), target))
            }
        };
        let view = self.changes_state.tree_view();
        move |cancel| {
            let changes = changes(cancel);
            let files = CommitFiles::of(&changes.changes, &changes.gitlinks, view);
            let compared = compared.map(|work| {
                let compared = work(cancel);
                CommitFiles::of(&compared.changes, &compared.gitlinks, view)
            });
            Loaded {
                changes,
                files,
                compared,
            }
        }
    }

    // The details of the commit shown, see `Load`, and the focus to put back.
    fn show_loaded(&mut self, load: Load, loaded: Loaded, focus: Option<DetailFocus>) {
        let Loaded {
            changes,
            files,
            compared,
        } = loaded;
        let repository = self.repository;
        let shown = load.shown().clone();
        let commit = repository
            .commit(&shown)
            .expect("the details open on a commit of the repository");
        let changes_state = match (load, compared) {
            (Load::Compare { base, target, .. }, Some(compared)) => CommitChangesState::with_files(
                repository,
                self.ctx.clone(),
                self.tx.clone(),
                Some(base),
                target,
                compared,
            ),
            _ => CommitChangesState::with_files(
                repository,
                self.ctx.clone(),
                self.tx.clone(),
                None,
                shown,
                files,
            ),
        };
        self.swap_changes(changes_state).free_elsewhere();
        self.files_state
            .set_commit(commit, &changes.changes, &changes.gitlinks);
        self.commit = commit;
        drop_elsewhere(std::mem::replace(&mut self.changes, changes.changes));

        self.commit_detail_state.offset = 0;
        // the diff of the changes tab and the files load in the background, see `update_layout`
        if let Some(focus) = focus {
            self.restore_focus(focus);
        }
    }

    pub fn refresh(&self) {
        self.tx.send(AppEvent::Reload);
    }

    // What to show again once the repository is reloaded.
    pub fn refresh_context(&self) -> RefreshViewContext {
        let list_context = ListRefreshViewContext::from(self.as_list_state());
        // also while the details of a commit in it are shown over it
        let compare = match &self.compare {
            Comparing::No => None,
            Comparing::Shown(compare) | Comparing::Parked(compare, _) => Some(compare.clone()),
        };
        RefreshViewContext::Detail {
            list_context,
            tab: self.tab,
            compare,
            focus: self.focus(),
            queries: Box::new(self.queries()),
        }
    }
}

// Moves in or expands and collapses a file tree; returns whether the event was handled.
fn handle_tree_event(
    event: UserEvent,
    mut update: impl FnMut(&dyn Fn(&mut FileTreeState)),
) -> bool {
    match event {
        UserEvent::NavigateDown
        | UserEvent::NavigateUp
        | UserEvent::GoToTop
        | UserEvent::GoToBottom
        | UserEvent::HalfPageDown
        | UserEvent::HalfPageUp
        | UserEvent::PageDown
        | UserEvent::PageUp
        | UserEvent::ScrollDown
        | UserEvent::ScrollUp
        | UserEvent::Wheel(_) => update(&|tree: &mut FileTreeState| {
            tree.navigate(event);
        }),
        UserEvent::NavigateRight => update(&FileTreeState::expand),
        UserEvent::NavigateLeft => update(&FileTreeState::collapse),
        UserEvent::ToggleTreeView => update(&FileTreeState::toggle_view),
        // enter expands and collapses directories instead of closing the details
        UserEvent::Confirm => update(&FileTreeState::toggle),
        _ => return false,
    }
    true
}
