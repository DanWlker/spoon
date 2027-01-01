use std::rc::Rc;

use ratatui::{crossterm::event::KeyEvent, layout::Rect, Frame};

use crate::{
    background::Loads,
    context::AppContext,
    event::Sender,
    git::{CommitHash, Repository},
    keybind::UserEvent,
    keys::KeyList,
    layout::{Direction, Panel, Size, Target, ZoomPanel},
    pointer::OnPicks,
    view::{
        detail::{DetailFocus, DetailView, TreeViews},
        list::ListView,
        local_changes::LocalChangesView,
        RefreshViewContext,
    },
    widget::{commit_list::CommitListState, local_changes::LocalChangesState},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    Default,
    List,
    Detail,
    // the details comparing two commits
    Compare,
    LocalChanges,
}

#[derive(Debug, Default)]
pub enum View<'a> {
    // none, while the page is taken out to build the next one on its commit list
    #[default]
    Default,
    List(Box<ListView<'a>>),
    Detail(Box<DetailView<'a>>),
    LocalChanges(Box<LocalChangesView<'a>>),
}

// Calls the same method on whichever page is shown, `default` without one.
macro_rules! on_page {
    ($view:expr_2021, $page:ident => $call:expr_2021, $default:expr_2021) => {
        match $view {
            View::Default => $default,
            View::List($page) => $call,
            View::Detail($page) => $call,
            View::LocalChanges($page) => $call,
        }
    };
}

// What the page loads in the background for its keys.
impl Loads for View<'_> {
    fn acts_on_loading(&self, event: UserEvent) -> bool {
        on_page!(self, view => view.acts_on_loading(event), false)
    }

    fn load_for(&mut self, event: UserEvent) {
        on_page!(self, view => view.load_for(event), {})
    }
}

impl<'a> View<'a> {
    pub fn handle_event(&mut self, event: UserEvent, key_event: KeyEvent) {
        on_page!(self, view => view.handle_event(event, key_event), {})
    }

    // Focuses the panel of `target` the mouse points at and selects its `row` there, see
    // `OnPicks`; false when the page has no such panel.
    pub fn point(&mut self, target: Target, row: Option<usize>, picks: OnPicks) -> bool {
        on_page!(self, view => view.point(target, row, picks), false)
    }

    // Clears the picks of the page but in the panel of `target`, see `App::clear_picks_off`.
    pub fn clear_picks_off(&mut self, target: Option<Target>) {
        on_page!(self, view => view.clear_picks_off(target), {})
    }

    // Whether the focused list is picking from where a visual selection started.
    pub fn is_visual(&self) -> bool {
        on_page!(self, view => view.is_visual(), false)
    }

    // `focused` is false while another panel, like the refs sidebar, has the focus;
    // the page shows its selection dimmed then.
    pub fn render(&mut self, f: &mut Frame, area: Rect, focused: bool) {
        on_page!(self, view => view.render(f, area, focused), {})
    }

    pub fn update_layout(&mut self, area: Rect) {
        on_page!(self, view => view.update_layout(area), {})
    }

    // Whether the local changes are being staged or unstaged on another thread, which the app's
    // `running` task doesn't cover, or load again.
    pub fn is_files_loading(&self) -> bool {
        match self {
            View::LocalChanges(view) => view.state.is_files_loading(),
            View::Default | View::List(_) | View::Detail(_) => false,
        }
    }

    // Starts loading what the page shows on another thread, as drawing does.
    pub fn load_in_background(&mut self) {
        match self {
            View::Detail(view) => view.load_in_background(),
            View::LocalChanges(view) => view.load_in_background(),
            View::Default | View::List(_) => {}
        }
    }

    // Loads the diff shown again, once the diffs are shown otherwise.
    pub fn reload_diff(&mut self) {
        match self {
            View::Detail(view) => view.reload_diff(),
            View::LocalChanges(view) => view.state.reload_diff(),
            View::Default | View::List(_) => {}
        }
    }

    // Starts the search of the commits without waiting for typing to settle, for a key acting
    // on its matches.
    pub fn search_now(&mut self) {
        match self {
            View::List(view) => view.search_now(),
            View::Detail(view) => view.search_now(),
            View::Default | View::LocalChanges(_) => {}
        }
    }

    // When what waits for typing to settle starts: the search of the commits, see
    // `CommitListState::search_changed`, or the diff of the folder a filter changed the files of,
    // see `LocalChangesState::diff_due`.
    pub fn settles_at(&self) -> Option<std::time::Instant> {
        match self {
            View::LocalChanges(view) => view.state.diff_due(),
            _ => self.as_list_state()?.search_due(),
        }
    }

    // Whether what the page shows loads in the background, see `Job`.
    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        let search = self
            .as_list_state()
            .is_some_and(CommitListState::is_search_pending);
        search
            || match self {
                View::Detail(view) => view.is_loading(),
                View::LocalChanges(view) => view.is_loading(),
                View::Default | View::List(_) => false,
            }
    }

    pub fn prepare_graph_uploads(&mut self) {
        on_page!(self, view => view.prepare_graph_uploads(), {})
    }

    pub fn drain_pending_graph_uploads(&mut self) -> Vec<String> {
        on_page!(self, view => view.drain_pending_graph_uploads(), Vec::new())
    }

    // The keys of what has the focus in the view, see `Keys`.
    pub fn keys(&self) -> KeyList {
        on_page!(self, view => view.keys(), KeyList::default())
    }

    // Moves the focus to the panel of the page that way; false when there is none.
    pub fn move_focus(&mut self, direction: Direction) -> bool {
        match self {
            View::Detail(view) => view.move_focus(direction),
            View::LocalChanges(view) => view.move_focus(direction),
            _ => false,
        }
    }

    // The panel alt and the arrow keys resize, by its `size`; none when the page has no such
    // border there.
    pub fn resizable_panel(&self, size: Size) -> Option<Panel> {
        match (self, size) {
            (View::Detail(view), Size::Width) if view.shows_tree() => Some(Panel::DetailTree),
            (View::Detail(_), Size::Height) => Some(Panel::Details),
            (View::LocalChanges(_), Size::Width) => Some(Panel::Files),
            (View::LocalChanges(view), Size::Height) => Some(view.height_panel()),
            _ => None,
        }
    }

    // What the view shows, to tell when the screen must be cleared of the graph images.
    pub fn kind(&self) -> ViewKind {
        match self {
            View::Default => ViewKind::Default,
            View::List(_) => ViewKind::List,
            View::Detail(view) if view.is_comparing() => ViewKind::Compare,
            View::Detail(_) => ViewKind::Detail,
            View::LocalChanges(_) => ViewKind::LocalChanges,
        }
    }

    pub fn image_clear_area(&self, area: Rect) -> Option<Rect> {
        match self {
            View::Default | View::List(_) => None,
            View::Detail(view) => Some(view.image_clear_area(area)),
            View::LocalChanges(_) => Some(area),
        }
    }

    // The panel with the focus, unless the sidebar has it; None while the page is replaced.
    pub fn focused_panel(&self) -> Option<ZoomPanel> {
        match self {
            View::Default => None,
            View::List(_) => Some(ZoomPanel::Commits),
            View::Detail(view) => Some(match view.focus() {
                DetailFocus::List => ZoomPanel::Commits,
                DetailFocus::Info
                | DetailFocus::Files
                | DetailFocus::Pane
                | DetailFocus::Submodule => ZoomPanel::Details,
            }),
            View::LocalChanges(view) => Some(view.state.focused_panel()),
        }
    }

    // Another panel, like the refs sidebar, takes the focus from the page.
    pub fn blur(&mut self) {
        if let View::LocalChanges(view) = self {
            view.state.focus_files();
        }
    }

    // Selects the commit in the commit list, focusing it; false when the view has none or doesn't
    // show the commit.
    pub fn select_commit(&mut self, commit: &CommitHash) -> bool {
        match self {
            View::List(view) => view.select_commit(commit),
            View::Detail(view) => view.select_commit(commit),
            _ => false,
        }
    }

    pub fn clear_picked_commits(&mut self) {
        match self {
            View::List(view) => view.clear_picks(),
            View::Detail(view) => view.clear_picks(),
            _ => {}
        }
    }

    // The commit list of a view showing it, to build the next view on it.
    pub fn into_list_state(self) -> Option<CommitListState<'a>> {
        on_page!(self, view => Some(view.into_list_state()), None)
    }

    // The commit list of a view showing the commit graph.
    pub fn as_list_state(&self) -> Option<&CommitListState<'a>> {
        match self {
            View::List(view) => Some(view.as_list_state()),
            View::Detail(view) => Some(view.as_list_state()),
            View::Default | View::LocalChanges(_) => None,
        }
    }

    // While typing text or answering a prompt, every key goes to the view as is instead of being mapped to an event.
    pub fn is_capturing_keys(&self) -> bool {
        match self {
            View::LocalChanges(view) => view.is_capturing_keys(),
            View::Detail(view) => view.is_capturing_keys(),
            View::List(view) => view.as_list_state().is_typing_search(),
            View::Default => false,
        }
    }

    // Whether the commit message is typed, where pasted text keeps its lines and tabs.
    pub fn is_typing_message(&self) -> bool {
        matches!(self, View::LocalChanges(view) if view.state.is_editing())
    }

    // Whether the local changes have something to commit.
    pub fn can_commit(&self) -> bool {
        matches!(self, View::LocalChanges(view) if view.state.can_commit())
    }

    pub fn of_list(
        commit_list_state: CommitListState<'a>,
        repository: &'a Repository,
        ctx: Rc<AppContext>,
        tx: Sender,
    ) -> Self {
        View::List(Box::new(ListView::new(
            commit_list_state,
            repository,
            ctx,
            tx,
        )))
    }

    pub fn of_detail(
        commit_list_state: CommitListState<'a>,
        shown: CommitHash,
        views: TreeViews,
        repository: &'a Repository,
        ctx: Rc<AppContext>,
        tx: Sender,
    ) -> Self {
        View::Detail(Box::new(DetailView::new(
            commit_list_state,
            shown,
            views,
            repository,
            ctx,
            tx,
        )))
    }

    pub fn of_local_changes(
        commit_list_state: CommitListState<'a>,
        local_changes_state: LocalChangesState<'a>,
        ctx: Rc<AppContext>,
        tx: Sender,
    ) -> Self {
        View::LocalChanges(Box::new(LocalChangesView::new(
            commit_list_state,
            local_changes_state,
            ctx,
            tx,
        )))
    }

    pub fn refresh(&mut self) {
        on_page!(self, view => view.refresh(), {})
    }

    // What to show again once the repository is reloaded, None while no page is shown.
    pub fn refresh_context(&self) -> Option<RefreshViewContext> {
        on_page!(self, view => Some(view.refresh_context()), None)
    }
}
