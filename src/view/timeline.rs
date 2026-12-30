use std::rc::Rc;

use ratatui::{
    crossterm::event::KeyEvent,
    layout::{Constraint, Layout, Rect},
    text::Line,
    widgets::Widget,
    Frame,
};

use crate::{
    background::Loads,
    context::AppContext,
    event::{AppEvent, Sender},
    git::{DiffWork, Repository},
    keybind::UserEvent,
    keys::{register_moving_keys, KeyList, Keys},
    layout::{fit_size, Direction, Edge, Panel, RowMap, Target},
    pointer::OnPicks,
    search::{SearchKind, SearchOutcome},
    view::{
        apply_selection, commit_event, copy_paths, copy_selection, edit_files, file_link,
        query_or_search_status, register_apply_key, register_commit_keys, register_file_text_keys,
        revision_matches, revision_spans, CopyForm, FileHistory,
    },
    widget::diff_pane::register_diff_keys,
    widget::tree_query::{type_query, typing_keys},
    widget::{
        diff::Step,
        diff_pane::DiffPane,
        style::{
            loading_note, mark_selected_row, panel_block, panel_title, render_panel_scrollbar,
            ListCursor,
        },
        tree_query::{find_around, QueryKind, SearchDirection, TreeQuery},
    },
};

// The commits changing a file, over everything, with the file's changes in the selected one beside
// them, see `UserEvent::Timeline`.
#[derive(Debug)]
pub struct TimelineView {
    history: FileHistory,
    cursor: ListCursor,
    // the focus is on the commits while it is outside the diff
    pane: DiffPane,
    // another commit selected, its diff starting to load once drawn, see `poll_loading`: a held
    // key starts it only for the commit it stops on
    diff_stale: bool,
    // the search of the diff
    query: TreeQuery,
    ctx: Rc<AppContext>,
    tx: Sender,
}

// The diff of the selected commit: the keys on it wait for it, moving through it too, and those
// going into it; typed into the search of the commits, or acting on them, they don't. The commits
// to move through and search, and the file's newest name, which is opened in the editor, are those
// of its history, see `FileHistory`.
impl Loads for TimelineView {
    fn acts_on_loading(&self, event: UserEvent) -> bool {
        self.acts_on_history(event) || self.acts_on_diff(event)
    }

    fn load_for(&mut self, event: UserEvent) {
        if self.acts_on_history(event) {
            let index = self.history.wait(&self.tx);
            self.show_history(index);
        }
        if self.acts_on_diff(event) {
            self.pane.wait_loading();
        }
    }
}

impl TimelineView {
    fn acts_on_history(&self, event: UserEvent) -> bool {
        use UserEvent::*;
        // those going into the diff, or acting on the commit selected
        let on_shown = matches!(
            event,
            NavigateRight | FocusPanel(_) | FocusRight | FocusLeft
        ) || commit_event(event, &self.history[self.cursor.selected()].commit)
            .is_some();
        self.history.is_walking()
            && (matches!(event, OlderCommit | NewerCommit | Edit)
                || !(self.pane.is_focused() || on_shown))
    }

    fn acts_on_diff(&self, event: UserEvent) -> bool {
        use UserEvent::*;
        let into = matches!(event, Confirm | NavigateRight | FocusPanel(2) | FocusRight);
        !self.query.is_editing()
            && (self.pane.is_focused() || into)
            && (self.diff_stale || self.pane.loading_since().is_some())
    }

    // The history walked, still on the commit it opened on, at `index` in it: its diff loads again
    // when the file moved there, which only the commit before it tells, see `diff_work`.
    fn show_history(&mut self, index: Option<usize>) {
        let Some(index) = index else {
            return;
        };
        self.cursor.select(index, self.history.len());
        let older = self.history.get(index + 1);
        self.diff_stale |= older.is_some_and(|older| older.path != self.history[index].path);
    }

    // The commits changing the file, on the last one changing it up to `commit`.
    #[cfg(test)]
    pub fn new(
        repository: &Repository,
        commit: &crate::git::CommitHash,
        path: &str,
        ctx: Rc<AppContext>,
        tx: Sender,
    ) -> Result<Self, String> {
        let cancel = crate::background::Cancel::default();
        let revision = repository.last_revision_work(commit, path)(&cancel)?;
        let walking =
            crate::background::Job::read(tx.clone(), repository.file_history_work(commit, path));
        let mut view = Self::of(FileHistory::of(revision, walking), ctx, tx);
        view.load_for(UserEvent::OlderCommit);
        view.show_selected(repository);
        view.pane.wait_loading();
        Ok(view)
    }

    // The view of the file's `history` on the commit it opens on; its diff loads with
    // `show_selected`.
    pub fn of(history: FileHistory, ctx: Rc<AppContext>, tx: Sender) -> Self {
        TimelineView {
            history,
            cursor: ListCursor::default(),
            pane: DiffPane::default(),
            diff_stale: false,
            query: TreeQuery::default(),
            ctx,
            tx,
        }
    }

    // The work loading the file's changes in the selected commit, from the path it had before
    // when it moved.
    fn diff_work(&self, repository: &Repository) -> DiffWork {
        let revision = &self.history[self.cursor.selected()];
        let mut paths = vec![revision.path.as_str()];
        if let Some(older) = self.history.get(self.cursor.selected() + 1) {
            if older.path != revision.path {
                paths.push(&older.path);
            }
        }
        repository.commit_diff_work(&revision.commit, &paths, self.ctx.diff_options.get())
    }

    // The diff of the commit selected now, loading on another thread, the screen keeping up with
    // the keys meanwhile, see `poll_loading`; from the diff, it stays in the diff of that one.
    pub fn show_selected(&mut self, repository: &Repository) {
        let in_diff = self.pane.is_focused();
        let work = self.diff_work(repository);
        self.pane
            .load_in_background(self.tx.clone(), repository.converted_paths(), work);
        if in_diff {
            self.pane.enter();
        }
    }

    // Before drawing: the diff of the commit selected since starts loading, the diff loaded in
    // the background shows once it is; so does the file's history.
    pub fn poll_loading(&mut self, repository: &Repository) {
        let index = self.history.poll(&self.tx);
        self.show_history(index);
        if std::mem::take(&mut self.diff_stale) {
            self.show_selected(repository);
        }
        self.pane.poll_loading();
    }

    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        self.history.is_walking() || self.diff_stale || self.pane.loading_since().is_some()
    }

    // Selects another commit; in the diff, it stays there, on the first hunk.
    fn select(&mut self, index: usize) {
        let index = index.min(self.history.len() - 1);
        if index == self.cursor.selected() {
            return;
        }
        self.cursor.select(index, self.history.len());
        self.diff_stale = true;
    }

    // The path of the file in the selected commit, for the page bar.
    pub fn path(&self) -> &str {
        &self.history[self.cursor.selected()].path
    }

    // The file of the hunk selected, while the diff has the focus: one of several of a folder's.
    fn hunk_file(&self) -> String {
        let file = self.pane.cursor_file();
        file.map_or_else(|| self.path().into(), String::from)
    }

    // What the editor opens: the file under its newest name; of a folder, that of the hunk.
    fn edited_path(&self) -> Option<String> {
        let newest = &self.history[0].path;
        match newest.ends_with('/') {
            true => self.pane.cursor_file().map(String::from),
            false => Some(newest.clone()),
        }
    }

    // While typing a search, every key goes to it as is.
    pub fn is_diff_focused(&self) -> bool {
        self.pane.is_focused()
    }

    pub fn is_typing(&self) -> bool {
        self.query.is_editing()
    }

    pub fn handle_event(&mut self, event: UserEvent, key: KeyEvent, repository: &Repository) {
        if self.query.is_editing() {
            let kind = self.query_kind();
            if type_query(&self.ctx, &mut self.query, key, kind) == Some(QueryKind::Search) {
                self.search(SearchDirection::Current);
            }
            self.update_query_status();
            return;
        }
        self.load_before(event);
        let in_diff = self.pane.is_focused();
        match event {
            // the search, then out of the lines and hunks, then closes
            UserEvent::Cancel => {
                if self.query.clear() {
                    self.update_query_status();
                } else if !self.pane.back() {
                    self.tx.send(AppEvent::CloseOverlay);
                }
            }
            UserEvent::FocusPanel(1) => while self.pane.back() {},
            UserEvent::FocusPanel(2) | UserEvent::NavigateRight if !in_diff => {
                self.pane.enter();
            }
            // side by side, h goes to the old side before it goes back
            UserEvent::NavigateLeft | UserEvent::NavigateRight
                if self.pane.can_switch_side(event) =>
            {
                self.pane.switch_side(event);
            }
            UserEvent::NavigateLeft if in_diff => {
                self.pane.back();
            }
            UserEvent::OlderCommit => self.select(self.cursor.selected() + 1),
            UserEvent::NewerCommit => self.select(self.cursor.selected().saturating_sub(1)),
            UserEvent::Search => {
                // from the commits, or from the diff while it has the focus
                let from = match in_diff {
                    true => self.pane.selected_row(),
                    false => self.cursor.selected(),
                };
                self.query.start_search(from);
                self.update_query_status();
            }
            UserEvent::GoToNext => self.search(SearchDirection::Next),
            UserEvent::GoToPrevious => self.search(SearchDirection::Previous),
            // the file under its newest name, as it is in the working tree; from the diff, at the
            // first line of the picked lines or the hunk
            UserEvent::Edit => {
                let line = self.pane.selected_lines().map(|lines| *lines.start());
                if let Some(path) = self.edited_path() {
                    self.tx.send(edit_files(repository, &[path.as_str()], line));
                }
            }
            _ if in_diff => self.handle_diff_event(event, repository),
            _ => self.handle_commits_event(event),
        }
    }

    // The keys on the commits: moving, and acting on the selected one; every scroll key moves
    // the commits.
    fn handle_commits_event(&mut self, event: UserEvent) {
        let total = self.history.len();
        let before = self.cursor.selected();
        if self.cursor.navigate(event, total) {
            // the offset moves even when the selection stays, like ctrl-e/y; the diff only reloads
            // when another commit is selected
            if self.cursor.selected() != before {
                self.diff_stale = true;
            }
            return;
        }
        let commit = &self.history[self.cursor.selected()].commit;
        if let Some(event) = commit_event(event, commit) {
            self.tx.send(event);
        }
    }

    // The keys in the diff: moving the selected hunk or line, copying it and linking to it.
    fn handle_diff_event(&mut self, event: UserEvent, repository: &Repository) {
        let step = Step::of(event);
        if let Some(step) = step {
            self.pane.step(step);
            return;
        }
        match event {
            UserEvent::Confirm => {
                self.pane.enter();
            }
            UserEvent::ToggleSelect => self.pane.toggle_range(),
            UserEvent::Select => {
                if let Some(event) = apply_selection(&self.pane) {
                    self.tx.send(event);
                }
            }
            UserEvent::IncreaseDiffContext | UserEvent::DecreaseDiffContext => {
                self.adjust_diff_context(event, repository)
            }
            UserEvent::ToggleTreeView => self.ctx.toggle_diff_layout(),
            UserEvent::ShortCopy => {
                if let Some(text) = self.pane.selected_text() {
                    self.tx
                        .send(copy_selection(text, self.pane.selected_name()));
                }
            }
            // the file as named at the commit, like the details
            UserEvent::FullCopy => {
                let path = self.hunk_file();
                let paths = [path.as_str()];
                self.tx.send(copy_paths(repository, paths, CopyForm::Full));
            }
            // the file at the commit, at the selected lines
            UserEvent::OpenInBrowser | UserEvent::CopyLink => {
                let revision = &self.history[self.cursor.selected()];
                let lines = self.pane.selected_lines();
                let link = file_link(event, &revision.commit, &self.hunk_file(), lines);
                self.tx.send(link);
            }
            _ => {
                self.pane.scroll(event);
            }
        }
    }

    // Shows more or less of the file around the changes in the selected commit.
    fn adjust_diff_context(&mut self, event: UserEvent, repository: &Repository) {
        if self.ctx.adjust_diff_context(event) {
            self.reload_diff(repository);
        }
    }

    // Loads the diff of the selected commit again, once the diffs are shown otherwise.
    pub fn reload_diff(&mut self, repository: &Repository) {
        // loading on another thread, selected again once loaded
        let selection = self.pane.selection();
        let work = self.diff_work(repository);
        self.pane
            .load_in_background(self.tx.clone(), repository.converted_paths(), work);
        self.pane.restore(selection);
    }

    // Searches the diff while it has the focus, else the commits, by hash, date or subject.
    fn search(&mut self, direction: SearchDirection) {
        let Some(search) = self.query.search().map(String::from) else {
            return;
        };
        let options = self.ctx.search_options.get();
        let from = self.query.step_from(if self.pane.is_focused() {
            self.pane.selected_row()
        } else {
            self.cursor.selected()
        });
        if self.pane.is_focused() {
            self.pane.search(&search, from, direction, options);
        } else {
            let history = &self.history;
            let found = find_around(history.len(), from, direction, |i| {
                revision_matches(&self.ctx, &history[i], &search, options)
            });
            if let Some(index) = found {
                self.select(index);
            }
        }
        self.update_query_status();
    }

    // How the search of what has the focus went: the commits, or the rows of the diff.
    fn search_outcome(&self) -> Option<SearchOutcome> {
        let query = self.query.search()?;
        let options = self.ctx.search_options.get();
        let selected = match self.pane.is_focused() {
            true => return self.pane.search_outcome(query, options),
            false => self.cursor.selected(),
        };
        let matched = self
            .history
            .iter()
            .map(|revision| revision_matches(&self.ctx, revision, query, options));
        Some(SearchOutcome::of(query, selected, matched))
    }

    fn update_query_status(&self) {
        let kind = self.query_kind();
        let event = query_or_search_status(&self.ctx, &self.query, kind, || self.search_outcome());
        self.tx.send(event);
    }

    // The text or the diff is searched as text, the commits by name.
    fn query_kind(&self) -> SearchKind {
        if self.pane.is_focused() {
            SearchKind::Text
        } else {
            SearchKind::Names
        }
    }

    // Alt and the arrow keys: right into the diff, left back to the commits.
    pub fn move_focus(&mut self, direction: Direction) {
        match direction {
            Direction::Right if !self.pane.is_focused() => {
                self.pane.enter();
            }
            Direction::Left => while self.pane.back() {},
            _ => {}
        }
    }

    // The keys of the timeline working where the focus is, the most useful first: the status bar
    // shows as many as fit, the keys popup all; see `Keys`.
    pub fn register_keys(k: &mut Keys<Self>) {
        use UserEvent::*;
        let diff = |v: &Self| v.pane.is_focused();
        let commits = |v: &Self| !v.pane.is_focused();
        // a diff without hunks, like a rename's, has nothing to go into; one loading shows the key,
        // which waits for it, so it doesn't flicker off while moving through the commits
        let enterable = move |v: &Self| {
            commits(v)
                && (v.pane.loading_since().is_some()
                    || v.pane.diff().is_some_and(|d| !d.hunks.is_empty()))
        };
        // the main action in the diff, and its own keys
        fn pane(v: &TimelineView) -> Option<&DiffPane> {
            v.pane.is_focused().then_some(&v.pane)
        }
        register_apply_key(k, pane);
        k.add(
            &[OlderCommit, NewerCommit],
            "older/newer commit",
            "Select the older/newer commit, from the diff too",
        );
        register_diff_keys(k, pane, |v| v.ctx.diff_options.get().context);
        register_file_text_keys(k, diff, diff);
        k.add(&[NavigateLeft], "back", "Into the diff/back out of it")
            .when(move |v| diff(v) && !v.pane.can_switch_side(NavigateLeft));
        k.add(
            &[NavigateRight],
            "into the diff",
            "Into the diff/back out of it",
        )
        .when(enterable);
        register_commit_keys(k, commits);
        register_moving_keys(k, |_| true, "Move down/up");
        k.quiet(
            &[SelectDown, SelectUp],
            "Select the older/newer commit, on the commits",
        )
        .when(commits);
        k.add(
            &[Search],
            "search",
            "Search the commits (hash, date, subject), or the diff",
        );
        k.add(
            &[GoToNext, GoToPrevious],
            "next/previous match",
            "Go to the next/previous match",
        );
        k.add(
            &[Edit],
            "edit",
            "Open the file, under its newest name, as it is in the working tree in $VISUAL or $EDITOR; from the diff, at the selected lines",
        )
        .when(|v| v.edited_path().is_some());
        k.quiet(&[FocusPanel(1)], "Focus the commits").when(diff);
        k.quiet(&[FocusPanel(2)], "Focus the diff").when(enterable);
        k.add(
            &[Cancel],
            "back",
            "Clear the search, back out of the diff, then close",
        )
        .when(diff);
        k.add(
            &[Cancel],
            "close",
            "Clear the search, back out of the diff, then close",
        )
        .when(commits);
    }

    // Clears the lines picked unless `target` is the diff, see `App::clear_picks_off`.
    pub fn clear_picks_off(&mut self, target: Option<Target>) {
        if target != Some(Target::TimelineDiff) {
            self.pane.clear_picks();
        }
    }

    // Focuses what the mouse points at and selects its row there, see `View::point`.
    pub fn point(&mut self, target: Target, row: Option<usize>, picks: OnPicks) -> bool {
        match (target, row) {
            (Target::TimelineCommits, row) => {
                while self.pane.back() {}
                if let Some(row) = row {
                    self.select(row);
                }
            }
            (Target::TimelineDiff, row) => self.pane.point(row, picks),
            _ => return false,
        }
        true
    }

    pub fn is_visual(&self) -> bool {
        self.pane.is_visual()
    }

    pub fn keys(&self) -> KeyList {
        if self.query.is_editing() {
            return typing_keys(self.query_kind());
        }
        let mut keys = Keys::of(self);
        Self::register_keys(&mut keys);
        keys.list()
    }

    pub fn render(&mut self, f: &mut Frame, area: Rect) {
        let ctx = self.ctx.clone();
        let theme = &ctx.color_theme;
        let buf = f.buffer_mut();
        // the commits beside the diff, resizable; both keep some room
        let width = ctx.layout.borrow().size(
            Panel::TimelineCommits,
            (u32::from(area.width) * 35 / 100) as u16,
        );
        let width = fit_size(width, area.width, 20, 20);
        let [list_area, diff_area] =
            Layout::horizontal([Constraint::Length(width), Constraint::Min(0)]).areas(area);
        ctx.layout
            .borrow_mut()
            .place(Panel::TimelineCommits, list_area, Edge::Right);

        // the commits, the selected one with the bar
        let focused = !self.pane.is_focused();
        let count = self.history.len();
        // the search in the title of the panel it applies to, like its highlights
        let indicator = |shown: bool| self.query.indicator(None).filter(|_| shown);
        let position = self.history.position(self.cursor.selected());
        let notes = position.into_iter().chain(indicator(focused));
        let block =
            panel_block(focused, theme).title(panel_title("[1] Commits", notes, focused, theme));
        let inner = block.inner(list_area);
        block.render(list_area, buf);
        let scrolloff = ctx.ui_config.common.scrolloff as usize;
        let offset = self.cursor.fit(inner.height as usize, count, scrolloff);
        let shown = RowMap::Rows {
            first: offset,
            count,
        };
        let mut layout = ctx.layout.borrow_mut();
        layout.frame(Target::TimelineCommits, list_area);
        layout.record(Target::TimelineCommits, inner, shown);
        drop(layout);
        let rows = self.history.iter().enumerate().skip(offset);
        for ((i, revision), y) in rows.zip(inner.top()..inner.bottom()) {
            if i == self.cursor.selected() {
                mark_selected_row(buf, inner, y, focused, theme);
            }
            // the search of the commits highlighted, not the diff's
            let search = self.query.search().filter(|_| focused);
            let line = Line::from(revision_spans(&ctx, revision, search));
            buf.set_line(inner.x, y, &line, inner.width);
        }
        let thumb = render_panel_scrollbar(buf, list_area, count, offset, focused, theme);
        ctx.layout
            .borrow_mut()
            .record_thumb(Target::TimelineCommits, thumb);

        // the file's changes in it
        let path = self.history[self.cursor.selected()].path.clone();
        let notes = [path].into_iter().chain(indicator(!focused));
        let notes = notes
            .chain(ctx.diff_options.get().whitespace.note())
            .chain(loading_note(self.pane.loading_since()));
        let title = panel_title("[2] Diff", notes, !focused, theme);
        let search = self.query.search().filter(|_| !focused);
        self.pane.render_panel(
            diff_area,
            Target::TimelineDiff,
            title,
            buf,
            &ctx,
            !focused,
            search,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use ratatui::{
        backend::TestBackend,
        crossterm::event::{KeyCode, KeyModifiers},
        Terminal,
    };

    use super::*;
    use crate::{
        event::EventController,
        git::CommitHash,
        git::SortCommit,
        test_support::{
            git::{git, GitRepository},
            ui::test_ctx,
        },
        widget::diff::DiffLayout,
    };

    #[test]
    fn test_timeline_shows_the_changes_of_each_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        fs::write(path.join("a"), "one\ntwo\n").unwrap();
        repo.add(&["a"]);
        repo.commit("c1", "2024-01-01");
        fs::write(path.join("other"), "x\n").unwrap();
        repo.add(&["other"]);
        repo.commit("not a", "2024-01-02");
        git(path, &["mv", "a", "b"]);
        repo.commit("c2", "2024-01-03");
        fs::write(path.join("b"), "one\nTWO\n").unwrap();
        repo.add(&["b"]);
        repo.commit("c3", "2024-01-04");
        let head = CommitHash::from(repo.rev_parse_head().as_str());
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let ec = EventController::without_terminal();
        let mut view = TimelineView::new(&repository, &head, "b", test_ctx(), ec.sender()).unwrap();
        let key = KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);
        let press = |view: &mut TimelineView, event| view.handle_event(event, key, &repository);
        let subjects: Vec<&str> = view.history.iter().map(|r| r.subject.as_str()).collect();
        // the commit not changing the file left out
        assert_eq!(subjects, ["c3", "c2", "c1"]);
        let raw = |view: &TimelineView| view.pane.diff().unwrap().raw.clone();
        assert!(raw(&view).contains("+TWO"));

        // into the diff, the hunks then the lines; older keeps it in the diff
        press(&mut view, UserEvent::NavigateRight);
        press(&mut view, UserEvent::Confirm);
        assert!(view.pane.is_selecting_lines());
        // more context loads the diff again on another thread, the selection kept
        press(&mut view, UserEvent::IncreaseDiffContext);
        assert!(view.pane.loading_since().is_some());
        // moving in the diff waits for it too
        assert!(view.waits_for(UserEvent::NavigateDown));
        view.pane.wait_loading();
        assert!(view.pane.is_selecting_lines());
        press(&mut view, UserEvent::DecreaseDiffContext);
        view.pane.wait_loading();
        press(&mut view, UserEvent::OlderCommit);
        // loading in the background once drawn, entered once loaded: the rename, from the path
        // before it; with no hunk, back on the commits
        view.poll_loading(&repository);
        view.pane.wait_loading();
        assert!(raw(&view).contains("rename from a"));
        assert!(!view.pane.is_focused());
        // nothing to go into there, and the commits already have the focus
        assert!(!view.keys().takes(UserEvent::NavigateRight));
        assert!(!view.keys().takes(UserEvent::FocusPanel(2)));
        assert!(!view.keys().takes(UserEvent::FocusPanel(1)));
        press(&mut view, UserEvent::NewerCommit);
        press(&mut view, UserEvent::NavigateRight);
        press(&mut view, UserEvent::OlderCommit);
        press(&mut view, UserEvent::OlderCommit);
        // from the commits, the diff loads once drawn, the key into it shown meanwhile; it waits
        // for it, moving between the commits doesn't
        assert!(view.waits_for(UserEvent::NavigateRight));
        assert!(view.pane.loading_since().is_none());
        view.poll_loading(&repository);
        assert!(view.pane.loading_since().is_some());
        assert!(view.keys().takes(UserEvent::NavigateRight));
        assert!(view.waits_for(UserEvent::NavigateRight));
        assert!(!view.waits_for(UserEvent::NavigateDown));
        assert!(!view.waits_for(UserEvent::ShortCopy));
        view.pane.wait_loading();
        assert!(raw(&view).contains("+two"));
        assert!(view.keys().takes(UserEvent::FocusPanel(2)));

        // j and k move between the commits
        press(&mut view, UserEvent::NavigateUp);
        press(&mut view, UserEvent::NavigateUp);
        press(&mut view, UserEvent::NavigateUp);
        assert_eq!(view.cursor.selected(), 0);
        press(&mut view, UserEvent::GoToBottom);
        assert_eq!(view.cursor.selected(), 2);

        // the commits searched by subject
        press(&mut view, UserEvent::Search);
        for c in "c2".chars() {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
            view.handle_event(UserEvent::Unknown, key, &repository);
        }
        assert_eq!(view.history[view.cursor.selected()].subject, "c2");
    }

    // The timeline opens on its commit before the file's history is walked: moving through the
    // commits, searching them and opening the file under its newest name wait for it, acting on
    // the commit shown doesn't. Once walked, the diff of a rename shows the name before.
    #[test]
    fn test_timeline_opens_before_its_history_is_walked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        fs::write(path.join("a"), "one\ntwo\n").unwrap();
        repo.add(&["a"]);
        repo.commit("c1", "2024-01-01");
        git(path, &["mv", "a", "b"]);
        repo.commit("c2", "2024-01-02");
        let c2 = CommitHash::from(repo.rev_parse_head().as_str());
        fs::write(path.join("b"), "one\nTWO\n").unwrap();
        repo.add(&["b"]);
        repo.commit("c3", "2024-01-03");
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let ec = EventController::without_terminal();
        let cancel = crate::background::Cancel::default();
        let revision = repository.last_revision_work(&c2, "b")(&cancel).unwrap();
        let (walk, walked) = std::sync::mpsc::channel::<()>();
        let work = repository.file_history_work(&c2, "b");
        let walking = crate::background::Job::read(ec.sender(), move |cancel| {
            walked.recv().unwrap();
            work(cancel)
        });
        let history = FileHistory::of(revision, walking);
        let mut view = TimelineView::of(history, test_ctx(), ec.sender());
        view.show_selected(&repository);
        view.pane.wait_loading();
        view.poll_loading(&repository);
        assert_eq!(view.path(), "b");
        assert!(view.pane.diff().unwrap().raw.contains("+two"));

        use UserEvent::*;
        for event in [NavigateDown, OlderCommit, GoToBottom, Search, Edit] {
            assert!(view.waits_for(event), "{event:?}");
        }
        for event in [ShortCopy, Checkout, Confirm, NavigateRight, Cancel] {
            assert!(!view.waits_for(event), "{event:?}");
        }
        view.pane.enter();
        assert!(!view.waits_for(NavigateDown));
        assert!(view.waits_for(OlderCommit));
        while view.pane.back() {}

        walk.send(()).unwrap();
        let key = KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);
        view.handle_event(OlderCommit, key, &repository);
        // the commits after the one opened on are there too
        let subjects: Vec<&str> = view.history.iter().map(|r| r.subject.as_str()).collect();
        assert_eq!(subjects, ["c3", "c2", "c1"]);
        assert_eq!(view.cursor.selected(), 2);
        view.handle_event(NewerCommit, key, &repository);
        view.poll_loading(&repository);
        view.pane.wait_loading();
        assert!(view.pane.diff().unwrap().raw.contains("rename from a"));
    }

    // Nothing pressed, the diff of a rename shows the name before once the history is walked.
    #[test]
    fn test_rename_shown_once_the_history_is_walked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        fs::write(path.join("a"), "one\ntwo\n").unwrap();
        repo.add(&["a"]);
        repo.commit("c1", "2024-01-01");
        git(path, &["mv", "a", "b"]);
        repo.commit("c2", "2024-01-02");
        let head = CommitHash::from(repo.rev_parse_head().as_str());
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let ec = EventController::without_terminal();
        let cancel = crate::background::Cancel::default();
        let revision = repository.last_revision_work(&head, "b")(&cancel).unwrap();
        let work = repository.file_history_work(&head, "b");
        let history = FileHistory::of(revision, crate::background::Job::read(ec.sender(), work));
        let mut view = TimelineView::of(history, test_ctx(), ec.sender());
        // from the commit alone, a file added
        view.show_selected(&repository);
        view.pane.wait_loading();
        assert!(!view.pane.diff().unwrap().raw.contains("rename from a"));
        let index = view.history.wait(&view.tx);
        view.show_history(index);
        view.poll_loading(&repository);
        view.pane.wait_loading();
        assert!(view.pane.diff().unwrap().raw.contains("rename from a"));
    }

    // Selecting another commit, its diff loading, the diff before stays shown, the title saying so.
    #[test]
    fn test_diff_stays_while_the_next_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        for (text, date) in [("first", "2024-01-01"), ("second", "2024-01-02")] {
            fs::write(path.join("a"), format!("{text}\n")).unwrap();
            repo.add(&["a"]);
            repo.commit(text, date);
        }
        let head = CommitHash::from(repo.rev_parse_head().as_str());
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let ec = EventController::without_terminal();
        let mut view = TimelineView::new(&repository, &head, "a", test_ctx(), ec.sender()).unwrap();
        // the diff panel alone, the subjects of the commits beside it naming them too
        let diff = |view: &mut TimelineView| {
            let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
            let frame = terminal.draw(|f| view.render(f, f.area())).unwrap();
            let rows = frame.buffer.content.chunks(100);
            rows.map(|r| r[40..].iter().map(|c| c.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(diff(&mut view).contains("second"));

        let key = KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);
        view.handle_event(UserEvent::OlderCommit, key, &repository);
        assert!(view.is_loading());
        // as drawing does, which starts it
        view.poll_loading(&repository);
        // the diff before stays, without a note while it is quick, see `shows_loading`
        let loading = diff(&mut view);
        assert!(
            loading.contains("second") && !loading.contains("loading…"),
            "{loading}"
        );
        view.pane.wait_loading();
        let loaded = diff(&mut view);
        assert!(
            loaded.contains("first") && !loaded.contains("second") && !loaded.contains("loading…"),
            "{loaded}"
        );
    }

    // Side by side, h and l each show only where they switch sides; h backs out of the diff from
    // the old side, which the hints say.
    #[test]
    fn test_side_keys_show_where_they_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        for (text, date) in [("first", "2024-01-01"), ("second", "2024-01-02")] {
            fs::write(path.join("a"), format!("{text}\n")).unwrap();
            repo.add(&["a"]);
            repo.commit(text, date);
        }
        let head = CommitHash::from(repo.rev_parse_head().as_str());
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let ec = EventController::without_terminal();
        let ctx = test_ctx();
        ctx.diff_layout.set(DiffLayout::Split);
        let mut view = TimelineView::new(&repository, &head, "a", ctx, ec.sender()).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
        let key = KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);
        let mut press = |view: &mut TimelineView, event| {
            view.handle_event(event, key, &repository);
            terminal.draw(|f| view.render(f, f.area())).unwrap();
        };
        let hint = |view: &TimelineView, event| {
            let hints = view.keys().hints();
            hints
                .into_iter()
                .find(|(events, _)| events.contains(&event))
                .map(|(_, text)| text)
        };
        press(&mut view, UserEvent::NavigateRight);
        press(&mut view, UserEvent::Confirm);
        // on the old side, "-first"
        assert_eq!(
            hint(&view, UserEvent::NavigateLeft).as_deref(),
            Some("back")
        );
        assert_eq!(
            hint(&view, UserEvent::NavigateRight).as_deref(),
            Some("new side")
        );
        press(&mut view, UserEvent::NavigateRight);
        assert_eq!(
            hint(&view, UserEvent::NavigateLeft).as_deref(),
            Some("old side")
        );
        assert_eq!(hint(&view, UserEvent::NavigateRight), None);
    }

    #[test]
    fn test_scroll_keys_scroll_the_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        for i in 0..20 {
            fs::write(path.join("a"), format!("{i}\n")).unwrap();
            repo.add(&["a"]);
            repo.commit(&format!("c{i}"), "2024-01-01");
        }
        let head = CommitHash::from(repo.rev_parse_head().as_str());
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let ec = EventController::without_terminal();
        let mut view = TimelineView::new(&repository, &head, "a", test_ctx(), ec.sender()).unwrap();
        view.cursor.fit(5, view.history.len(), 0);
        view.cursor.select(5, view.history.len());
        let key = KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);

        // ctrl-e and ctrl-y scroll the window alone, the selected commit staying
        let before = (view.cursor.selected(), view.cursor.offset());
        view.handle_event(UserEvent::ScrollDown, key, &repository);
        assert_eq!(view.cursor.selected(), before.0);
        assert_eq!(view.cursor.offset(), before.1 + 1);
        view.handle_event(UserEvent::ScrollUp, key, &repository);
        assert_eq!(view.cursor.offset(), before.1);

        // a page moves the selection and keeps the rows it scrolled
        view.handle_event(UserEvent::PageDown, key, &repository);
        assert!(view.cursor.selected() > before.0);
        assert!(view.cursor.offset() >= before.1);
    }
}
