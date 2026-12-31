use std::rc::Rc;

use ratatui::{crossterm::event::KeyEvent, layout::Rect, Frame};

use crate::{
    background::Loads,
    context::AppContext,
    event::{AppEvent, Sender},
    external::{editor_command, merge_tool_command},
    git::FilesSnapshot,
    keybind::{Scope, UserEvent},
    keys::KeyList,
    layout::{Direction, Panel, Target, ZoomPanel},
    pointer::OnPicks,
    view::{
        copy_paths, copy_selection, copy_tree_paths, query_or_search_status, CopyForm,
        ListRefreshViewContext, RefreshViewContext,
    },
    widget::{
        commit_list::CommitListState,
        diff::Step,
        local_changes::{
            ExternalRequest, LocalChangesPanel, LocalChangesSection, LocalChangesSnapshot,
            LocalChangesState, Request,
        },
        tree_query::Toward,
    },
};

#[derive(Debug)]
pub struct LocalChangesView<'a> {
    commit_list_state: CommitListState<'a>,
    local_changes_state: LocalChangesState<'a>,

    ctx: Rc<AppContext>,
    tx: Sender,
}

impl Loads for LocalChangesView<'_> {
    fn acts_on_loading(&self, event: UserEvent) -> bool {
        self.local_changes_state.acts_on_loading(event)
    }

    fn load_for(&mut self, event: UserEvent) {
        self.local_changes_state.load_for(event);
    }
}

impl<'a> LocalChangesView<'a> {
    pub fn new(
        commit_list_state: CommitListState<'a>,
        local_changes_state: LocalChangesState<'a>,
        ctx: Rc<AppContext>,
        tx: Sender,
    ) -> LocalChangesView<'a> {
        LocalChangesView {
            commit_list_state,
            local_changes_state,
            ctx,
            tx,
        }
    }

    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        self.local_changes_state.is_diff_loading() || self.local_changes_state.is_counting()
    }

    pub fn is_files_loading(&self) -> bool {
        self.local_changes_state.is_files_loading()
    }

    // See `LocalChangesState::diff_due`.
    pub fn diff_due(&self) -> Option<std::time::Instant> {
        self.local_changes_state.diff_due()
    }

    // Starts loading the diff of the row the cursor moved to on another thread, or shows it once
    // loaded.
    pub fn load_in_background(&mut self) {
        self.local_changes_state
            .load_stale_diff_in_background(&self.tx);
        self.local_changes_state.load_counts(&self.tx);
    }

    // Loads the diff again, once the diffs are shown otherwise.
    pub fn reload_diff(&mut self) {
        self.local_changes_state.reload_diff();
    }

    // Before drawing: the diff of the row the cursor moved to.
    pub fn update_layout(&mut self, area: Rect) {
        self.load_in_background();
        self.local_changes_state.update_submodule_height(area);
        // the commit offered once the files loaded resolve the last conflict, see `LocalChangesState::offer_resolved_commit`
        self.send_request();
    }

    pub fn handle_event(&mut self, event: UserEvent, key: KeyEvent) {
        // the keys moving the cursor leave its diff to load in the background, see `update_layout`;
        // the others wait for what they act on, see `LocalChangesState::needs`
        self.local_changes_state.load_before(event);
        self.handle_event_inner(event, key);
        self.send_request();
    }

    // Asks the app for what the state queued, so no request waits for an unrelated later key.
    fn send_request(&mut self) {
        match self.local_changes_state.take_request() {
            // continuing a rebase runs in the background, the app refreshing once it is done
            Some(Request::Task(task)) => self.tx.send(AppEvent::StartTask(task)),
            // a commit, discard, stash or abort asks first
            Some(Request::Dialog(dialog)) => self.tx.send(AppEvent::OpenDialog(Box::new(dialog))),
            Some(Request::External(request)) => self.run_external(request),
            None => {}
        }
    }

    fn handle_event_inner(&mut self, event: UserEvent, key: KeyEvent) {
        // while typing, keys arrive unmapped, see App::run
        if self.local_changes_state.is_editing() {
            self.local_changes_state.handle_text_key(key);
            return;
        }
        if self.local_changes_state.is_typing_query() {
            self.local_changes_state.type_query_key(key);
            self.update_query_status();
            return;
        }

        // the diff copies its hunk or line; it doesn't get the keys of the files beside it, see
        // `Scope::LocalChangesDiff`
        if self.local_changes_state.is_diff_focused() && event == UserEvent::ShortCopy {
            if let Some(text) = self.local_changes_state.selected_diff_text() {
                let name = self.local_changes_state.selected_diff_name();
                self.tx.send(copy_selection(text, name));
            }
            return;
        }

        if let UserEvent::NavigateLeft | UserEvent::NavigateRight = event {
            if self.local_changes_state.switch_diff_side(event) {
                return;
            }
        }

        if self.local_changes_state.is_conflict_focused() {
            // the sides are side by side, the tools below them
            let direction = match event {
                UserEvent::NavigateLeft => Some(Direction::Left),
                UserEvent::NavigateRight => Some(Direction::Right),
                UserEvent::NavigateUp | UserEvent::SelectUp => Some(Direction::Up),
                UserEvent::NavigateDown | UserEvent::SelectDown => Some(Direction::Down),
                _ => None,
            };
            if let Some(direction) = direction {
                self.local_changes_state.move_conflict_item(direction);
                return;
            }
        }
        let options = self.ctx.search_options.get();
        match event {
            UserEvent::Cancel => {
                // the search of the diff, lines -> hunks -> files, or commit section -> files,
                // then clear the picked files, then the filter;
                // the page itself is left with tab, not closed
                let state = &mut self.local_changes_state;
                let _ = state.clear_diff_query()
                    || state.back()
                    || state.clear_picks()
                    || state.clear_query(options);
            }
            UserEvent::ToggleSelect => {
                self.local_changes_state.toggle_visual();
            }
            UserEvent::NextFile | UserEvent::PreviousFile => {
                let toward = Toward::of(event, UserEvent::NextFile);
                let result = self.local_changes_state.select_next_file(toward);
                self.after_action(result);
            }
            UserEvent::NextFolder | UserEvent::PreviousFolder => {
                let toward = Toward::of(event, UserEvent::NextFolder);
                let result = self.local_changes_state.select_next_folder(toward);
                self.after_action(result);
            }
            // as of the last commit, the local changes aren't blamed
            UserEvent::Blame | UserEvent::Timeline => {
                let state = &self.local_changes_state;
                let head = state.repository().head_commit();
                let path = match event {
                    UserEvent::Blame => state.single_target_file().map(String::from),
                    _ => state.timeline_path(),
                };
                if let (Some(path), Some(commit)) = (path, head) {
                    self.tx.send(match event {
                        UserEvent::Blame => AppEvent::OpenBlame {
                            commit,
                            path,
                            line: None,
                        },
                        _ => AppEvent::OpenTimeline { commit, path },
                    });
                }
            }
            UserEvent::Edit => {
                let result = self.local_changes_state.request_edit();
                self.after_action(result);
            }
            UserEvent::Commit => {
                let result = self.local_changes_state.commit();
                self.after_action(result);
            }
            UserEvent::Continue => self.local_changes_state.continue_rebase(),
            UserEvent::Abort => self.local_changes_state.request_abort(),
            UserEvent::Skip => self.local_changes_state.request_skip(),
            UserEvent::ToggleAmend => {
                let result = self.local_changes_state.toggle_amend();
                self.after_action(result);
            }
            UserEvent::Stash => {
                let result = self.local_changes_state.start_stash();
                self.after_action(result);
            }
            UserEvent::Search => {
                self.local_changes_state.start_query();
                self.update_query_status();
            }
            UserEvent::GoToNext | UserEvent::GoToPrevious => {
                let state = &mut self.local_changes_state;
                state.search_next(Toward::of(event, UserEvent::GoToNext), options);
                self.update_query_status();
            }
            UserEvent::Confirm => {
                let result = self.local_changes_state.enter();
                self.after_action(result);
            }
            UserEvent::Select => {
                let result = self.local_changes_state.select();
                self.after_action(result);
            }
            UserEvent::IncreaseDiffContext | UserEvent::DecreaseDiffContext => {
                self.local_changes_state.adjust_diff_context(event)
            }
            UserEvent::Discard => {
                let result = self.local_changes_state.request_discard();
                self.after_action(result);
            }
            UserEvent::FocusPanel(1) => {
                self.local_changes_state
                    .focus_section(LocalChangesSection::Unstaged);
            }
            UserEvent::FocusPanel(2) => {
                self.local_changes_state
                    .focus_section(LocalChangesSection::Staged);
            }
            UserEvent::FocusPanel(3) => {
                self.local_changes_state.focus_commit();
            }
            UserEvent::NavigateDown | UserEvent::SelectDown => {
                self.local_changes_state.step(Step::Next);
            }
            UserEvent::NavigateUp | UserEvent::SelectUp => {
                self.local_changes_state.step(Step::Prev);
            }
            UserEvent::GoToTop => {
                self.local_changes_state.step(Step::First);
            }
            UserEvent::GoToBottom => {
                self.local_changes_state.step(Step::Last);
            }
            UserEvent::NavigateRight => {
                self.local_changes_state.expand();
            }
            UserEvent::NavigateLeft => {
                self.local_changes_state.collapse();
            }
            UserEvent::ToggleTreeView if self.local_changes_state.is_diff_focused() => {
                self.ctx.toggle_diff_layout();
            }
            UserEvent::ToggleTreeView => {
                self.local_changes_state.toggle_tree_view();
            }
            // every scroll key scrolls what has the focus: the files or the submodule move, the
            // commit message, the diff or the conflict sides scroll
            UserEvent::HalfPageDown
            | UserEvent::HalfPageUp
            | UserEvent::PageDown
            | UserEvent::PageUp
            | UserEvent::ScrollDown
            | UserEvent::ScrollUp
            | UserEvent::Wheel(_) => {
                self.local_changes_state.scroll(event);
            }
            // y y and y f copy the paths of the picked files, else of the selected one; in the
            // diff, y f the path of the file of its hunk, as in every diff
            UserEvent::ShortCopy | UserEvent::FullCopy => {
                let form = CopyForm::of(event);
                let state = &self.local_changes_state;
                let repository = state.repository();
                if let (Some(file), UserEvent::FullCopy) = (state.diff_file(), event) {
                    self.tx.send(copy_paths(repository, [file.as_ref()], form));
                    return;
                }
                let picked = match state.is_diff_focused() {
                    true => vec![],
                    false => state.picked_paths(),
                };
                if let Some(copy) = copy_tree_paths(repository, &picked, state.selected_row(), form)
                {
                    self.tx.send(copy);
                }
            }
            UserEvent::Ignore => match self.local_changes_state.ignore_selected() {
                Ok(message) if message.is_empty() => {}
                result => self.tx.send(AppEvent::outcome(result)),
            },
            _ => {}
        }
    }

    // Clears the picks of the page but in the panel of `target`, see `App::clear_picks_off`.
    pub fn clear_picks_off(&mut self, target: Option<Target>) {
        self.local_changes_state.clear_picks_off(target);
    }

    // Focuses the panel the mouse points at, see `View::point`.
    pub fn point(&mut self, target: Target, row: Option<usize>, picks: OnPicks) -> bool {
        self.local_changes_state.point(target, row, picks)
    }

    pub fn is_visual(&self) -> bool {
        self.local_changes_state.is_picking()
    }

    pub fn keys(&self) -> KeyList {
        self.local_changes_state.keys()
    }

    pub fn move_focus(&mut self, direction: Direction) -> bool {
        let result = self.local_changes_state.move_focus(direction);
        let moved = *result.as_ref().unwrap_or(&true);
        self.after_action(result.map(|_| ()));
        self.send_request();
        moved
    }

    pub fn render(&mut self, f: &mut Frame, area: Rect, focused: bool) {
        let panel = LocalChangesPanel::new(self.ctx.clone(), focused);
        f.render_stateful_widget(panel, area, &mut self.local_changes_state);
    }
}

impl<'a> LocalChangesView<'a> {
    pub fn into_list_state(self) -> CommitListState<'a> {
        self.commit_list_state
    }

    fn as_list_state(&self) -> &CommitListState<'a> {
        &self.commit_list_state
    }

    // Turns amending on, with the message of the last commit in the commit section.
    pub fn start_amend(&mut self) -> Result<(), String> {
        let result = self.local_changes_state.start_amend();
        self.send_request();
        result
    }

    // Another panel takes the focus, leaving the diff and the message.
    pub fn blur(&mut self) {
        self.local_changes_state.focus_files();
    }

    pub fn local_change_count(&self) -> usize {
        self.local_changes_state.count()
    }

    pub fn has_conflicts(&self) -> bool {
        self.local_changes_state.has_conflicts()
    }

    // The submodule panel's graph images, drawn beside the files, see `CommitListState`.
    pub fn prepare_graph_uploads(&mut self) {
        self.local_changes_state.prepare_graph_uploads();
    }

    pub fn drain_pending_graph_uploads(&mut self) -> Vec<String> {
        self.local_changes_state.drain_pending_graph_uploads()
    }

    // Runs the editor or merge tool the state asked for, in place of the app.
    fn run_external(&self, request: ExternalRequest) {
        let command = match request {
            ExternalRequest::Editor(paths, line) => {
                let editor = self.local_changes_state.repository().editor();
                editor_command(&editor, &paths, line)
            }
            ExternalRequest::MergeTool(path) => {
                let tool = self.ctx.core_config.git.merge_tool.as_deref();
                merge_tool_command(self.local_changes_state.toplevel(), &path, tool)
            }
        };
        self.tx.send(AppEvent::RunExternal(command));
    }

    // See `LocalChangesState::click_message`.
    pub fn click_message(&mut self, x: u16, y: u16) {
        self.local_changes_state.click_message(x, y);
    }

    // See `LocalChangesState::drag_message`.
    pub fn drag_message(&mut self, x: u16, y: u16) {
        self.local_changes_state.drag_message(x, y);
    }

    // See `LocalChangesState::selected_message`.
    pub fn selected_message(&self) -> Option<String> {
        self.local_changes_state.selected_message()
    }

    pub fn is_typing_message(&self) -> bool {
        self.local_changes_state.is_editing()
    }

    pub fn can_commit(&self) -> bool {
        self.local_changes_state.can_commit()
    }

    pub fn is_capturing_keys(&self) -> bool {
        let state = &self.local_changes_state;
        state.is_editing() || state.is_typing_query()
    }

    // Shows the search or filter being typed in the status line, else how the search went.
    fn update_query_status(&self) {
        let state = &self.local_changes_state;
        let (query, kind) = (state.active_query(), state.query_kind());
        let event = query_or_search_status(&self.ctx, query, kind, || state.search_outcome());
        self.tx.send(event);
    }

    fn after_action(&self, result: Result<(), String>) {
        if let Err(err) = result {
            self.tx.send(AppEvent::NotifyError(err));
        }
    }

    // The panel whose height changes with alt-up and alt-down: the unstaged files over the
    // staged ones from them, else the commit message under the diff.
    pub fn height_panel(&self) -> Panel {
        if self.local_changes_state.is_files_focused() {
            Panel::Unstaged
        } else {
            Panel::Commit
        }
    }

    pub fn focused_panel(&self) -> ZoomPanel {
        self.local_changes_state.focused_panel()
    }

    // The scope of the keys: the diff, or the rest of the page.
    pub fn scope(&self) -> Scope {
        if self.local_changes_state.is_diff_focused() {
            Scope::LocalChangesDiff
        } else {
            Scope::LocalChanges
        }
    }

    // Reloads the changes, keeping the selection, for those made outside the app.
    // Returns whether the files changed.
    pub fn reload_files(&mut self, files: FilesSnapshot) -> bool {
        let changed = self.local_changes_state.reload_if_changed(files);
        self.send_request();
        changed
    }

    // Empties the message box once its commit is made.
    pub fn clear_draft(&mut self) {
        self.local_changes_state.clear_draft();
    }

    // What to restore of the page, after a refresh or coming back to it.
    pub fn context(&self) -> LocalChangesSnapshot {
        self.local_changes_state.snapshot()
    }

    pub fn refresh(&self) {
        self.tx.send(AppEvent::Reload);
    }

    // What to show again once the repository is reloaded.
    pub fn refresh_context(&self) -> RefreshViewContext {
        RefreshViewContext::LocalChanges {
            list_context: ListRefreshViewContext::from(self.as_list_state()),
            local_changes_context: self.context(),
        }
    }
}
