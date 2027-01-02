use std::{
    cell::Cell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{List, ListItem, Widget},
    Frame,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    background::{Cancel, Job},
    color::ColorTheme,
    context::AppContext,
    event::{AppEvent, Sender},
    git::{short_hash_len, Commit, CommitHash, Head, Ref, Repository, Tracking},
    graph::{Fold, Graph, GraphImageManager, GraphImages},
    keybind::UserEvent,
    layout::{Closes, RowMap, Target},
    pointer::OnPicks,
    protocol::{PreparedImage, PreparedImageCell},
    search::{SearchOptions, SearchOutcome, SearchTarget},
    widget::{
        picks::Picks,
        style::{
            mark_selected_bar, panel_block, panel_title, picked_note, picked_style,
            render_close_button, render_panel_scrollbar, selected_style, shown_width, ListCursor,
            LEFT_CAP, RIGHT_CAP,
        },
        tree_query::{
            find_around, highlighted_text, match_range, name_matches, SearchDirection, Toward,
            TreeQuery,
        },
    },
};

pub const ELLIPSIS: &str = "...";

// What part of the history the graph shows when not all of it, named in the title of the commits.
#[derive(Debug, Clone)]
pub enum FilterNote {
    // one branch's, like "main only", which the [x] of the commits shows all of again
    BranchOnly(String),
    // the commits of two refs diffed
    Compare(String),
}

impl FilterNote {
    pub fn text(&self) -> &str {
        match self {
            FilterNote::BranchOnly(text) | FilterNote::Compare(text) => text,
        }
    }
}

// before the labels of refs (Nerd Font): a branch whose upstream is on the same commit, a remote
// branch, a tag and a stash; a plain branch has none
const UPSTREAM_ICON: &str = "\u{f1616}";
pub const REMOTE_BRANCH_ICON: &str = "\u{f015f}";
pub const TAG_ICON: &str = "\u{f04f9}";
pub const STASH_ICON: &str = "\u{f01c}";

#[derive(Debug)]
pub struct CommitInfo<'a> {
    pub commit: &'a Commit,
    pub refs: Vec<&'a Ref>,
    // the local branches whose upstream is at the commit too, shown in their label, see `new`
    with_upstream: Vec<&'a str>,
    // on the history of HEAD; the other commits are dimmed
    on_head: bool,
    // of its line in the graph, which the labels of its branches have too
    line_color: Color,
}

impl<'a> CommitInfo<'a> {
    // A branch and its upstream at the commit show as one label, the branch's, marked by
    // `UPSTREAM_ICON`; other remote branches keep their own.
    pub fn new(
        commit: &'a Commit,
        mut refs: Vec<&'a Ref>,
        tracking: &'a FxHashMap<String, Tracking>,
        on_head: bool,
        line_color: Color,
    ) -> Self {
        let upstream_of = |r: &Ref| match r {
            Ref::Branch { name, .. } => tracking.get(name).map(|t| t.upstream.as_str()),
            _ => None,
        };
        let upstreams: Vec<&str> = refs
            .iter()
            .filter_map(|r| upstream_of(r))
            .filter(|u| {
                refs.iter()
                    .any(|r| matches!(r, Ref::RemoteBranch { name, .. } if name == u))
            })
            .collect();
        let with_upstream = refs
            .iter()
            .filter(|r| upstream_of(r).is_some_and(|u| upstreams.contains(&u)))
            .map(|r| r.name())
            .collect();
        refs.retain(
            |r| !matches!(r, Ref::RemoteBranch { name, .. } if upstreams.contains(&name.as_str())),
        );
        Self {
            commit,
            refs,
            with_upstream,
            on_head,
            line_color,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRefreshContext {
    query: String,
}

// How long the search waits once its query or options last changed before it runs, on another
// thread, as 100k commits take a while: typing on meanwhile runs none for each key.
pub const SEARCH_SETTLES_AFTER: Duration = Duration::from_millis(150);

// The search of the commits as it runs: the matches shown are of the query and options they were
// found with, see `CommitListState::searched`.
#[derive(Debug)]
enum SearchRun {
    Done,
    // changed since, it starts at `due`; once done, it selects the first match from `from`, or
    // leaves the selection with none
    Settling {
        due: Instant,
        from: Option<usize>,
    },
    Running {
        from: Option<usize>,
        searched: Option<(String, SearchOptions)>,
        job: Job<Vec<bool>>,
    },
}

// Whether the commit list dims the commits off the current branch, see `CommitInfo::on_head`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimming {
    OffHead,
    None,
}

// The commits of a graph as a list, row for row: what a row shows of its commit, its refs and
// whether it is dimmed, is asked of the repository when needed, for the rows drawn, so a list of
// 100k commits is made at once again on each reload.
#[derive(Debug)]
pub struct CommitListState<'a> {
    // shared, for the search to run on another thread
    repository: &'a Arc<Repository>,
    // the rows, see `graph`
    graph_image_manager: GraphImageManager<'a>,
    dimming: Dimming,

    // the search, typed like the others, see `TreeQuery`
    query: TreeQuery,
    // the app's, see `AppContext::search_options`
    search_options: Rc<Cell<SearchOptions>>,
    // the commits the search matches, and the query and options they were found with
    search_matches: Vec<bool>,
    searched: Option<(String, SearchOptions)>,
    search_run: SearchRun,

    // commits picked for commands on several commits
    picked: Picks<CommitHash>,
    // what part of the history is loaded, when not all of it
    filter_note: Option<FilterNote>,
    // the checked-out branch, its label in its own color; a detached HEAD gets a label
    head: Head,
    cursor: ListCursor,
    scrolloff: usize,
}

impl<'a> CommitListState<'a> {
    // The list of the commits of the graph of `repository`.
    pub fn new(
        repository: &'a Arc<Repository>,
        graph_image_manager: GraphImageManager<'a>,
        dimming: Dimming,
        search_options: Rc<Cell<SearchOptions>>,
        scrolloff: usize,
    ) -> CommitListState<'a> {
        let search_matches = vec![false; graph_image_manager.graph().commits.len()];
        CommitListState {
            repository,
            graph_image_manager,
            dimming,
            query: TreeQuery::default(),
            search_options,
            search_matches,
            searched: None,
            search_run: SearchRun::Done,
            picked: Picks::default(),
            filter_note: None,
            head: Head::None,
            cursor: ListCursor::default(),
            scrolloff,
        }
    }

    pub fn graph_area_cell_width(&self) -> u16 {
        self.graph_image_manager.graph_cell_width() + 1 // right pad
    }

    // The graph whose commits are the rows, in its order.
    fn graph(&self) -> &Graph<'a> {
        self.graph_image_manager.graph()
    }

    // The commit of each row.
    fn rows(&self) -> &[&'a Commit] {
        &self.graph().commits
    }

    // What the row shows of its commit.
    fn info(&self, row: usize) -> CommitInfo<'a> {
        let commit = self.rows()[row];
        let on_head = match self.dimming {
            Dimming::OffHead => self.repository.head_history().contains(&commit.commit_hash),
            Dimming::None => true,
        };
        let refs = self.repository.refs(&commit.commit_hash).iter().collect();
        let tracking = self.repository.branch_tracking();
        let line_color = self.line_color(&commit.commit_hash);
        let line_color = line_color.expect("the rows are the commits of the graph");
        CommitInfo::new(commit, refs, tracking, on_head, line_color)
    }

    // The color of the commit's line in the graph; none when the graph doesn't show it.
    pub fn line_color(&self, commit_hash: &CommitHash) -> Option<Color> {
        self.graph_image_manager.line_color(commit_hash)
    }

    // What the rows drawn show, from the first one shown.
    fn shown_infos(&self) -> Vec<CommitInfo<'a>> {
        let rows = self.cursor.offset()..(self.cursor.offset() + self.cursor.height());
        rows.take_while(|&row| row < self.len())
            .map(|row| self.info(row))
            .collect()
    }

    pub fn picked_commit_hashes(&self) -> &[CommitHash] {
        self.picked.as_slice()
    }

    pub fn is_picked(&self, commit_hash: &CommitHash) -> bool {
        self.picked.contains(commit_hash)
    }

    // Whether the commits are being selected from where the visual selection started.
    pub fn is_visual(&self) -> bool {
        self.cursor.is_visual()
    }

    // Starts or ends a visual selection, picking the commits from where it started to the selected
    // one.
    pub fn toggle_visual(&mut self) {
        if self.is_empty() {
            return;
        }
        self.cursor.toggle_visual();
        match self.cursor.is_visual() {
            true => self.picked.start_visual(),
            false => self.picked.finish_visual(),
        }
        self.sync_visual_picks();
    }

    // The commits from where the visual selection started to the cursor, see `Picks`.
    fn sync_visual_picks(&mut self) {
        let Some(range) = self.cursor.visual_range(self.len()) else {
            return;
        };
        let rows = &self.graph_image_manager.graph().commits[range];
        self.picked.sync_visual(rows.iter().map(|c| &c.commit_hash));
    }

    pub fn clear_picks(&mut self) {
        self.cursor.cancel_visual();
        self.picked.clear();
    }

    pub fn picks(&self) -> &Picks<CommitHash> {
        &self.picked
    }

    // The commits the visual selection covers, from where it started to the cursor; None when it
    // isn't visual.
    pub fn visual_rows(&self) -> Option<Vec<CommitHash>> {
        let start = self.cursor.visual_start()?;
        let mut covered: Vec<CommitHash> = self
            .cursor
            .visual_range(self.len())?
            .map(|row| self.rows()[row].commit_hash.clone())
            .collect();
        if start > self.cursor.selected() {
            covered.reverse();
        }
        Some(covered)
    }

    // A visual selection that `covered` these commits goes on once reloaded from where it started,
    // and ends when that commit is no longer shown, like in a folded merge. The rows it covers
    // changed, what it picked stays picked, see `Picks::keep_visual`.
    pub fn restore_visual(&mut self, covered: &[CommitHash]) {
        let start = covered.first().and_then(|hash| self.row_of(hash));
        self.cursor.set_visual_start(start);
        match start {
            None => self.picked.end_visual(),
            Some(_) if self.visual_rows().as_deref() != Some(covered) => self.picked.keep_visual(),
            Some(_) => {}
        }
        self.sync_visual_picks();
    }

    // Selects the commit at `row`, as the mouse does, see `OnPicks`.
    pub fn point(&mut self, row: Option<usize>, picks: OnPicks) {
        // no row, on empty space, is none picked
        let commit = row.and_then(|row| self.rows().get(row));
        let picked = commit.is_some_and(|commit| self.is_picked(&commit.commit_hash));
        if picks == OnPicks::ClearUnlessPicked && !picked {
            self.clear_picks();
        }
        let Some(row) = row.filter(|row| *row < self.len()) else {
            return;
        };
        self.select_in_view(row);
        self.sync_visual_picks();
    }

    // The picks of before a reload, of the commits still shown; a visual selection goes on once
    // the cursor is back, see `restore_visual`.
    pub fn restore_picks(&mut self, mut picked: Picks<CommitHash>) {
        self.cursor.cancel_visual();
        let shown = &self.graph_image_manager.graph().layout.positions;
        picked.retain(|hash| shown.contains_key(hash));
        self.picked = picked;
    }

    pub fn len(&self) -> usize {
        self.rows().len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows().is_empty()
    }

    // The first row shown, for the scrollbar of a read-only panel.
    pub fn offset(&self) -> usize {
        self.cursor.offset()
    }

    #[cfg(test)]
    pub fn subjects(&self) -> Vec<&str> {
        self.rows().iter().map(|c| c.subject.as_str()).collect()
    }

    pub fn update_height(&mut self, height: usize) {
        self.cursor.fit(height, self.len(), self.scrolloff);
    }

    pub fn ensure_visible_graph_uploaded(&mut self) {
        let shown = self.cursor.offset()..(self.cursor.offset() + self.cursor.height());
        self.ensure_graph_uploaded(shown.clone());
        self.graph_image_manager.forget_far_from(shown);
    }

    // Uploads the graph images of the commits of `rows`, those past the last left out.
    fn ensure_graph_uploaded(&mut self, rows: std::ops::Range<usize>) {
        let rows = rows.start.min(self.len())..rows.end.min(self.len());
        for row in rows {
            let hash = self.rows()[row].commit_hash.clone();
            self.graph_image_manager.ensure_uploaded(&hash);
        }
    }

    // The rows the list was last drawn with, 0 before the first draw.
    pub fn height(&self) -> usize {
        self.cursor.height()
    }

    // Uploads every commit's graph image, for a list whose height isn't known yet (the first
    // draw of the submodule panel).
    pub fn ensure_all_graph_uploaded(&mut self) {
        self.ensure_graph_uploaded(0..self.len());
    }

    pub fn drain_pending_graph_uploads(&mut self) -> Vec<String> {
        self.graph_image_manager.drain_pending_uploads()
    }

    // The graph images it left in the terminal, see `GraphImageManager::into_images`.
    pub fn into_graph_images(self) -> GraphImages {
        self.graph_image_manager.into_images()
    }

    pub fn select_next(&mut self) {
        self.select_in_view(self.cursor.selected() + 1);
        self.sync_visual_picks();
    }

    pub fn select_prev(&mut self) {
        self.select_in_view(self.cursor.selected().saturating_sub(1));
        self.sync_visual_picks();
    }

    pub fn select_first(&mut self) {
        self.select_in_view(0);
        self.sync_visual_picks();
    }

    pub fn select_last(&mut self) {
        self.select_in_view(usize::MAX);
        self.sync_visual_picks();
    }

    pub fn scroll_down(&mut self) {
        self.cursor.scroll_lines(1, self.len());
        self.sync_visual_picks();
    }

    pub fn scroll_up(&mut self) {
        self.cursor.scroll_lines(-1, self.len());
        self.sync_visual_picks();
    }

    // ctrl-f and ctrl-b, ctrl-d and ctrl-u, see `ListCursor::scroll_pages`.
    fn scroll_pages(&mut self, event: UserEvent) {
        self.cursor.scroll_pages(event, self.len());
        self.sync_visual_picks();
    }

    // Selects the commit at `index`, scrolling only when it isn't in view: the movement keys, the
    // search, and the refs and hashes picked elsewhere.
    fn select_in_view(&mut self, index: usize) {
        self.cursor.select(index, self.len());
    }

    // Selects the next (or previous) commit the search matches, wrapping around.
    pub fn select_next_match(&mut self, toward: Toward) {
        self.select_match_from(self.cursor.selected(), SearchDirection::from(toward));
    }

    // Selects the commit at `from` when the search matches it (`SearchDirection::Current`), else
    // the next or previous one it matches.
    fn select_match_from(&mut self, from: usize, direction: SearchDirection) {
        if let Some(index) = find_around(self.len(), from, direction, |i| self.search_matches[i]) {
            self.select_in_view(index);
        }
    }

    // The merges the graph was laid out with folded.
    pub fn folded(&self) -> &FxHashSet<CommitHash> {
        &self.graph_image_manager.graph().layout.folded
    }

    // Folds the selected merge commit with left, unfolds it with right; None for other events
    // and commits.
    pub fn fold_event(&self, event: UserEvent) -> Option<AppEvent> {
        let commit = self.selected_commit_hash();
        let merge = self.graph_image_manager.graph().layout.merges.get(commit)?;
        let fold = match (event, merge) {
            (UserEvent::NavigateLeft, Fold::Unfolded) => Fold::Folded,
            (UserEvent::NavigateRight, Fold::Folded) => Fold::Unfolded,
            _ => return None,
        };
        let commit = commit.clone();
        Some(AppEvent::FoldMerge { commit, fold })
    }

    // The subject of each commit shown, and whether it is on the current branch; for the tests.
    #[cfg(test)]
    pub fn on_head(&self) -> Vec<(&str, bool)> {
        (0..self.len())
            .map(|row| {
                let info = self.info(row);
                (info.commit.subject.as_str(), info.on_head)
            })
            .collect()
    }

    pub fn selected_commit_hash(&self) -> &CommitHash {
        &self.rows()[self.cursor.selected()].commit_hash
    }

    // The selected commit, counting from 1, and how many there are.
    pub fn position(&self) -> (usize, usize) {
        (self.cursor.selected() + 1, self.len())
    }

    // The selected commit and the commits shown.
    pub fn cursor(&self) -> ListCursor {
        self.cursor
    }

    // Shows the selected commit at `row` of those shown, where it can be.
    pub fn restore_selected_row(&mut self, row: usize) {
        let index = self.cursor.selected();
        self.cursor.select_at(index, row, self.len());
    }

    pub fn restore_scroll(&mut self, offset: usize) {
        self.cursor.show_from(offset, self.len());
    }

    pub fn set_filter_note(&mut self, note: Option<FilterNote>) {
        self.filter_note = note;
    }

    // Whether the graph shows only some of the history, see `set_filter_note`.
    pub fn is_filtered(&self) -> bool {
        self.filter_note.is_some()
    }

    pub fn is_branch_only(&self) -> bool {
        matches!(self.filter_note, Some(FilterNote::BranchOnly(_)))
    }

    pub fn set_head(&mut self, head: Head) {
        self.head = head;
    }

    // Selects the commit of the ref by its full name ("refs/heads/main", "stash@{0}"), or of a
    // detached "HEAD", when the graph shows it.
    pub fn select_ref(&mut self, ref_name: &str) {
        let target = match self.repository.head() {
            Head::Detached { target } if ref_name == "HEAD" => Some(target),
            _ => self
                .repository
                .all_refs()
                .into_iter()
                .find(|r| r.git_name() == ref_name)
                .map(Ref::target),
        };
        if let Some(row) = target.and_then(|target| self.row_of(target)) {
            self.select_in_view(row);
        }
    }

    // Selects the commit; false when the graph doesn't show it.
    pub fn select_commit_hash(&mut self, commit_hash: &CommitHash) -> bool {
        let index = self.row_of(commit_hash);
        if let Some(index) = index {
            self.select_in_view(index);
        }
        index.is_some()
    }

    // The row of the commit, None when the graph doesn't show it.
    fn row_of(&self, commit_hash: &CommitHash) -> Option<usize> {
        let graph = self.graph_image_manager.graph();
        graph.layout.positions.get(commit_hash).map(|&(_, row)| row)
    }

    // Typing the search, which takes every key.
    pub fn is_typing_search(&self) -> bool {
        self.query.is_editing()
    }

    // A search typed and kept, which n and N go through.
    pub fn search_applied(&self) -> bool {
        !self.query.is_editing() && self.query.search().is_some()
    }

    pub fn search_options(&self) -> SearchOptions {
        self.search_options.get()
    }

    // Starts typing the search, from the applied one, looking for matches from the selection.
    pub fn start_search(&mut self) {
        if !self.query.is_editing() {
            self.cursor.cancel_visual();
            self.picked.end_visual();
            let from = self.cursor.selected();
            self.query.start_search(from);
        }
    }

    // The search, where it looks in `part`, to highlight there.
    fn search_in(&self, part: SearchTarget) -> Option<&str> {
        self.query
            .search()
            .filter(|_| self.search_options.get().target.includes(part))
    }

    // The search to type into, see `search_changed`.
    pub fn query_mut(&mut self) -> &mut TreeQuery {
        &mut self.query
    }

    pub fn query(&self) -> &TreeQuery {
        &self.query
    }

    // Finds the matches again once the search or its options changed, once they stop changing
    // for a moment, see `SEARCH_SETTLES_AFTER`: while typing, the first from where it started;
    // else the selected commit stays, or the next match. A search running for before stops.
    pub fn search_changed(&mut self) {
        let from = self.query.step_from(self.cursor.selected());
        self.settle_search(Some(from), Instant::now() + SEARCH_SETTLES_AFTER);
    }

    fn settle_search(&mut self, from: Option<usize>, due: Instant) {
        self.search_run = SearchRun::Settling { due, from };
    }

    // When the search waiting for the query to settle starts, see `search_changed`.
    pub fn search_due(&self) -> Option<Instant> {
        match self.search_run {
            SearchRun::Settling { due, .. } => Some(due),
            SearchRun::Done | SearchRun::Running { .. } => None,
        }
    }

    // Whether the matches shown aren't those of the search shown yet, which keys acting on the
    // list wait for, see `finish_search`.
    pub fn is_search_pending(&self) -> bool {
        !matches!(self.search_run, SearchRun::Done)
    }

    // Before drawing: starts the search once due, or right away when `now`, like before a key
    // acting on its matches; shows the matches once found. Returns whether it did.
    pub fn poll_search(&mut self, tx: &Sender, now: bool) -> bool {
        if let SearchRun::Settling { due, from } = self.search_run {
            if now || Instant::now() >= due {
                let (searched, work) = self.search_work();
                // stopped once replaced, see `Job::read`
                let job = Job::read(tx.clone(), work);
                self.search_run = SearchRun::Running {
                    from,
                    searched,
                    job,
                };
            }
        }
        let found = match &self.search_run {
            SearchRun::Running { job, .. } => job.try_take(),
            SearchRun::Done | SearchRun::Settling { .. } => None,
        };
        let Some(matches) = found else {
            return false;
        };
        if let SearchRun::Running { from, searched, .. } =
            std::mem::replace(&mut self.search_run, SearchRun::Done)
        {
            self.show_matches(from, searched, matches);
        }
        true
    }

    // Shows the matches of the search, finding them or waiting for them: before a key acts on them.
    pub fn finish_search(&mut self) {
        let (from, searched, matches) =
            match std::mem::replace(&mut self.search_run, SearchRun::Done) {
                SearchRun::Done => return,
                SearchRun::Settling { from, .. } => {
                    let (searched, work) = self.search_work();
                    (from, searched, work(&Cancel::default()))
                }
                SearchRun::Running {
                    from,
                    searched,
                    job,
                } => (from, searched, job.wait()),
            };
        self.show_matches(from, searched, matches);
    }

    // The matches found, the first selected from where the search started.
    fn show_matches(
        &mut self,
        from: Option<usize>,
        searched: Option<(String, SearchOptions)>,
        matches: Vec<bool>,
    ) {
        self.search_matches = matches;
        self.searched = searched;
        if let Some(from) = from {
            self.select_match_from(from, SearchDirection::Current);
        }
    }

    pub fn search_refresh_context(&self) -> Option<SearchRefreshContext> {
        self.search_applied().then(|| SearchRefreshContext {
            query: self.query.search().unwrap_or_default().into(),
        })
    }

    // The search applied before the commits were loaded again, its matches found again in the
    // background right away, the selection staying.
    pub fn restore_search(&mut self, context: &SearchRefreshContext) {
        self.query = TreeQuery::with_search(context.query.clone());
        self.settle_search(None, Instant::now());
    }

    pub fn cancel_search(&mut self) {
        self.query = TreeQuery::default();
        self.search_run = SearchRun::Done;
        self.search_matches.fill(false);
        self.searched = None;
    }

    // Moves by the keys moving in a list: the selection, by pages, or only the view; returns
    // whether `event` was one of them.
    pub fn handle_navigation(&mut self, event: UserEvent) -> bool {
        match event {
            UserEvent::NavigateDown | UserEvent::SelectDown => self.select_next(),
            UserEvent::NavigateUp | UserEvent::SelectUp => self.select_prev(),
            UserEvent::GoToTop => self.select_first(),
            UserEvent::GoToBottom => self.select_last(),
            UserEvent::ScrollDown => self.scroll_down(),
            UserEvent::ScrollUp => self.scroll_up(),
            UserEvent::PageDown
            | UserEvent::PageUp
            | UserEvent::HalfPageDown
            | UserEvent::HalfPageUp => self.scroll_pages(event),
            // the selection stays, so its picks do
            UserEvent::Wheel(_) => {
                self.cursor.navigate(event, self.len());
            }
            _ => return false,
        }
        true
    }

    // How the search went, typed or kept, None without one.
    pub fn search_outcome(&self) -> Option<SearchOutcome> {
        let query = self.query.search()?;
        // the matches are still those of the search before
        if self.is_search_pending() {
            let query = query.to_string();
            return Some(SearchOutcome::Searching { query });
        }
        let selected = self.cursor.selected();
        Some(SearchOutcome::of(
            query,
            selected,
            self.search_matches.iter().copied(),
        ))
    }

    // What finds the commits the search matches, with the query and options it finds them with,
    // to run on another thread. A query typed on from the one before, with the same options,
    // matches only commits that one did (a longer substring, or subsequence when fuzzy, and a
    // stricter case), so only those are looked at again.
    fn search_work(
        &self,
    ) -> (
        Option<(String, SearchOptions)>,
        impl FnOnce(&Cancel) -> Vec<bool> + Send + 'static,
    ) {
        let options = self.search_options.get();
        let query = self.query.search().map(String::from);
        let narrowing = match (&self.searched, &query) {
            (Some((before, before_options)), Some(query)) => {
                *before_options == options && query.starts_with(before.as_str())
            }
            _ => false,
        };
        let before = narrowing.then(|| self.search_matches.clone());
        let repository = Arc::clone(self.repository);
        let rows = Arc::clone(&self.graph().layout.rows);
        let searched = query.clone().map(|query| (query, options));
        let work = move |cancel: &Cancel| {
            let all = repository.all_commits();
            let mut matches = vec![false; rows.len()];
            let Some(query) = query else {
                return matches;
            };
            for (row, &index) in rows.iter().enumerate() {
                // replaced, what it finds goes unused
                if row % 4096 == 0 && cancel.is_cancelled() {
                    break;
                }
                if before.as_ref().is_some_and(|before| !before[row]) {
                    continue;
                }
                matches[row] = commit_matches(&repository, &all[index], &query, options);
            }
            matches
        };
        (searched, work)
    }

    fn prepared_image(&self, commit: &Commit) -> &PreparedImage {
        self.graph_image_manager.prepared_image(&commit.commit_hash)
    }
}

// The rows of the commit list under the border of its panel.
pub fn commit_list_inner_height(height: u16) -> usize {
    height.saturating_sub(2) as usize
}

// A commit's date as the commit list shows it, see `[ui.list]` in the config.
pub fn format_date(ctx: &AppContext, date: &jiff::ZonedDateTime) -> String {
    let list = &ctx.ui_config.list;
    format_date_as(date, &list.date_format, list.date_local)
}

// A commit's date in `format`, in the local time zone or its own: as the commit list shows it or
// the commit info (`[ui.detail]`).
pub fn format_date_as(date: &jiff::ZonedDateTime, format: &str, local: bool) -> String {
    match local {
        true => date
            .with_time_zone(jiff::tz::TimeZone::system())
            .strftime(format),
        false => date.strftime(format),
    }
    .to_string()
}

// The commit list as the first panel of the graph: under a top border titled with its number,
// which stands out while it has the focus, and the count of picked commits.
pub fn render_commit_list_panel<'a>(
    f: &mut Frame,
    area: Rect,
    state: &mut CommitListState<'a>,
    ctx: &AppContext,
    focused: bool,
) {
    let theme = &ctx.color_theme;
    let picked = picked_note(state.picked_commit_hashes().len());
    let note = state
        .filter_note
        .as_ref()
        .map(|note| note.text().to_string());
    let notes = note.into_iter().chain(picked);
    let block =
        panel_block(focused, theme).title(panel_title("[2] Commits", notes, focused, theme));
    let inner = block.inner(area);
    f.render_widget(block, area);
    ctx.layout.borrow_mut().frame(Target::Commits, area);
    if let Some(FilterNote::BranchOnly(_)) = state.filter_note {
        if let Some(at) = render_close_button(f.buffer_mut(), area, theme) {
            let close = Target::Close(Closes::BranchOnly);
            ctx.layout.borrow_mut().record(close, at, RowMap::One);
        }
    }
    render_commit_list(ctx, inner, f.buffer_mut(), state);
    let rows = RowMap::Rows {
        first: state.cursor.offset(),
        count: state.len(),
    };
    ctx.layout.borrow_mut().record(Target::Commits, inner, rows);
    mark_commit_list_bar(f.buffer_mut(), inner, state, focused, &ctx.color_theme);
    let theme = &ctx.color_theme;
    let thumb = render_panel_scrollbar(
        f.buffer_mut(),
        area,
        state.len(),
        state.cursor.offset(),
        focused,
        theme,
    );
    ctx.layout.borrow_mut().record_thumb(Target::Commits, thumb);
}

// The bar at the selected commit of a list drawn in `inner`, on the border left of it: the graph
// starts right after it. Every list of commits marks its selection so, see `mark_selected_bar`.
pub fn mark_commit_list_bar(
    buf: &mut Buffer,
    inner: Rect,
    state: &CommitListState,
    focused: bool,
    theme: &ColorTheme,
) {
    let Some(row) = state.cursor.row() else {
        return;
    };
    let y = inner.y + row as u16;
    if inner.x > 0 && y < inner.bottom() && !state.is_empty() {
        mark_selected_bar(buf, inner.x - 1, y, focused, theme);
    }
}

// The commits in `area`, a column each for the graph with the subject, the name, hash and date.
pub fn render_commit_list(
    ctx: &AppContext,
    area: Rect,
    buf: &mut Buffer,
    state: &mut CommitListState,
) {
    state.update_height(area.height as usize);

    let list = &ctx.ui_config.list;
    let [graph_subject, name, hash, date] = Layout::horizontal(calc_cell_widths(
        area.width,
        list.subject_min_width,
        state.graph_area_cell_width(),
        list.name_width,
        list.date_width,
    ))
    .areas(area);
    // asked once for the rows drawn, which every column shows
    let shown = state.shown_infos();
    render_graph(buf, graph_subject, state, &shown);
    render_subject(ctx, buf, graph_subject, state, &shown);
    render_name(ctx, buf, name, state, &shown);
    render_hash(ctx, buf, hash, state, &shown);
    render_date(ctx, buf, date, state, &shown);
}

// The color of the text of the commit on row `i`: `fg`, or dimmed when it is not on the current
// branch; the selected one, being read, is all as bright as a subject.
fn text_fg(
    ctx: &AppContext,
    state: &CommitListState,
    i: usize,
    commit_info: &CommitInfo,
    fg: Color,
) -> Color {
    if state.cursor.row() == Some(i) {
        ctx.color_theme.list_subject_fg
    } else if commit_info.on_head {
        fg
    } else {
        ctx.color_theme.list_dimmed_fg
    }
}

fn render_graph(buf: &mut Buffer, area: Rect, state: &CommitListState, shown: &[CommitInfo]) {
    if area.is_empty() {
        return;
    }
    shown.iter().enumerate().for_each(|(i, commit_info)| {
        let y = area.top() + i as u16;
        for (x, image_cell) in drawn_graph(state, commit_info, area).iter().enumerate() {
            let cell = &mut buf[(area.left() + x as u16, y)];
            cell.set_symbol(image_cell.symbol());
            cell.set_style(image_cell.style());
            cell.set_diff_option(image_cell.diff_option());
        }
    });
}

// In `area`, where the graph is drawn too, each row's subject right after the row's graph, like
// `git log --graph`.
fn render_subject(
    ctx: &AppContext,
    buf: &mut Buffer,
    area: Rect,
    state: &CommitListState,
    shown: &[CommitInfo],
) {
    if area.is_empty() {
        return;
    }
    shown.iter().enumerate().for_each(|(i, commit_info)| {
        let inset = drawn_graph(state, commit_info, area).len();
        let row = Rect {
            x: area.x.saturating_add(inset as u16),
            y: area.y + i as u16,
            width: area.width.saturating_sub(inset as u16),
            height: 1,
        };
        let max_width = (row.width as usize).saturating_sub(2);
        if max_width == 0 {
            return;
        }
        let mut spans = refs_spans(
            commit_info,
            state.search_in(SearchTarget::Ref),
            state.search_options(),
            &state.head,
            &ctx.color_theme,
        );
        let ref_spans_width: usize = spans.iter().map(|s| s.width()).sum();
        let max_width = max_width.saturating_sub(ref_spans_width);
        let commit = commit_info.commit;
        let subject_fg = text_fg(ctx, state, i, commit_info, ctx.color_theme.list_subject_fg);
        if max_width > ELLIPSIS.len() {
            spans.extend(highlighted_cut(
                &commit.subject,
                max_width,
                Style::default().fg(subject_fg),
                state.search_in(SearchTarget::Subject),
                state.search_options(),
                &ctx.color_theme,
            ));
        }
        let item = to_commit_list_item(ctx, i, spans, state);
        Widget::render(List::new([item]), row, buf);
    });
}

fn render_name(
    ctx: &AppContext,
    buf: &mut Buffer,
    area: Rect,
    state: &CommitListState,
    shown: &[CommitInfo],
) {
    let max_width = (area.width as usize).saturating_sub(2);
    if area.is_empty() || max_width == 0 {
        return;
    }
    let items: Vec<ListItem> = shown
        .iter()
        .enumerate()
        .map(|(i, commit_info)| {
            let commit = commit_info.commit;
            let above = i.checked_sub(1).map(|i| &shown[i].commit.author_name);
            // a run of the same is shown once, at its top, as the dates are; and on the
            // selected row, being read, or where the search matches it
            let searched = state.search_in(SearchTarget::Author).is_some_and(|query| {
                name_matches(&commit.author_name, query, state.search_options())
            });
            let selected = state.cursor.row() == Some(i);
            if above == Some(&commit.author_name) && !searched && !selected {
                return to_commit_list_item(ctx, i, vec![], state);
            }
            let name_fg = text_fg(ctx, state, i, commit_info, ctx.color_theme.list_name_fg);
            let spans = highlighted_cut(
                &commit.author_name,
                max_width,
                Style::default().fg(name_fg),
                state.search_in(SearchTarget::Author),
                state.search_options(),
                &ctx.color_theme,
            );
            to_commit_list_item(ctx, i, spans, state)
        })
        .collect();
    Widget::render(List::new(items), area, buf);
}

fn render_hash(
    ctx: &AppContext,
    buf: &mut Buffer,
    area: Rect,
    state: &CommitListState,
    shown: &[CommitInfo],
) {
    if area.is_empty() {
        return;
    }
    let items: Vec<ListItem> = shown
        .iter()
        .enumerate()
        .map(|(i, commit_info)| {
            let hash_fg = text_fg(ctx, state, i, commit_info, ctx.color_theme.list_hash_fg);
            // the short hash shown of the whole one searched, see `commit_matches`
            let hash = &commit_info.commit.commit_hash;
            let spans = highlighted_text(
                hash.as_str(),
                hash.as_short_hash().len(),
                Style::default().fg(hash_fg),
                state.search_in(SearchTarget::Hash),
                state.search_options(),
                &ctx.color_theme,
            );
            to_commit_list_item(ctx, i, spans, state)
        })
        .collect();
    Widget::render(List::new(items), area, buf);
}

fn render_date(
    ctx: &AppContext,
    buf: &mut Buffer,
    area: Rect,
    state: &CommitListState,
    shown: &[CommitInfo],
) {
    if area.is_empty() {
        return;
    }
    let dates: Vec<String> = shown
        .iter()
        .map(|info| format_date(ctx, &info.commit.author_date))
        .collect();
    let items: Vec<ListItem> = shown
        .iter()
        .enumerate()
        .map(|(i, commit_info)| {
            let above = i.checked_sub(1).map(|i| &dates[i]);
            if above == Some(&dates[i]) && state.cursor.row() != Some(i) {
                return to_commit_list_item(ctx, i, vec![], state);
            }
            let theme = &ctx.color_theme;
            let date_fg = text_fg(ctx, state, i, commit_info, theme.list_date_fg);
            to_commit_list_item(ctx, i, vec![dates[i].clone().fg(date_fg)], state)
        })
        .collect();
    Widget::render(List::new(items), area, buf);
}

fn to_commit_list_item<'a>(
    ctx: &AppContext,
    i: usize,
    spans: Vec<Span<'a>>,
    state: &CommitListState,
) -> ListItem<'a> {
    let mut spans = spans;
    spans.insert(0, Span::raw(" "));
    spans.push(Span::raw(" "));
    let mut line = Line::from(spans);
    let index = state.cursor.offset() + i;
    let selected = index == state.cursor.selected();
    let picked = state.is_picked(&state.rows()[index].commit_hash);
    // while selecting, the cursor is picked like the rows it extends; after v stops it goes
    // back to the selected color
    if picked && (state.is_visual() || !selected) {
        // spans keep their own colors over the line's, so each one takes the picked style
        let picked = picked_style(&ctx.color_theme);
        line.spans = line
            .spans
            .into_iter()
            .map(|span| span.patch_style(picked))
            .collect();
        line = line.patch_style(picked);
    } else if selected {
        line = line.patch_style(selected_style(&ctx.color_theme));
    }
    ListItem::new(line)
}

// Whether the search matches the commit, in what it looks in: its subject, author, whole hash (a
// pasted one finds it, as in the blame and the timeline), the rest of its message or its refs (not
// stashes), the longest to look in last, only when the others don't match. The body is text, never
// fuzzy: scattered letters are in nearly every long one.
fn commit_matches(
    repository: &Repository,
    commit: &Commit,
    query: &str,
    options: SearchOptions,
) -> bool {
    let matches = |text: &str| name_matches(text, query, options);
    options.target.includes(SearchTarget::Subject) && matches(&commit.subject)
        || options.target.includes(SearchTarget::Author) && matches(&commit.author_name)
        || options.target.includes(SearchTarget::Hash) && matches(commit.commit_hash.as_str())
        || options.target.includes(SearchTarget::Body)
            && match_range(&commit.body, query, options).is_some()
        || options.target.includes(SearchTarget::Ref)
            && repository
                .refs(&commit.commit_hash)
                .iter()
                .any(|r| !matches!(r, Ref::Stash { .. }) && matches(r.name()))
}

// `text` cut to `width` with an ellipsis, what `search` matches in it highlighted, as everywhere.
pub fn highlighted_cut(
    text: &str,
    width: usize,
    style: Style,
    search: Option<&str>,
    options: SearchOptions,
    theme: &ColorTheme,
) -> Vec<Span<'static>> {
    if text.chars().map(shown_width).sum::<usize>() <= width {
        return highlighted_text(text, text.len(), style, search, options, theme);
    }
    // the bytes of the first chars that fit before the ellipsis, measured as they are drawn
    let limit = width.saturating_sub(ELLIPSIS.len());
    let mut used = 0;
    let shown = text
        .char_indices()
        .find(|(_, c)| {
            used += shown_width(*c);
            used > limit
        })
        .map_or(text.len(), |(i, _)| i);
    let mut spans = highlighted_text(text, shown, style, search, options, theme);
    spans.push(Span::styled(ELLIPSIS, style));
    spans
}

// The refs at the commit as labels tinted with their colors, each with its icon: branches and remote
// branches in the color of their line, tags and stashes, what `search` matches in their names
// highlighted. What is checked out is filled with its color. The commit list and the details show them alike.
pub fn refs_spans(
    commit_info: &CommitInfo,
    search: Option<&str>,
    options: SearchOptions,
    head: &Head,
    color_theme: &ColorTheme,
) -> Vec<Span<'static>> {
    let mut spans = vec![];
    if matches!(head, Head::Detached { target } if *target == commit_info.commit.commit_hash) {
        let style = filled_label_style(color_theme.list_ref_head_fg).bold();
        spans.push(cap(LEFT_CAP, style));
        spans.push(Span::styled("HEAD", style));
        spans.push(cap(RIGHT_CAP, style));
        spans.push(Span::raw(" "));
    }
    let head_branch = match head {
        Head::Branch { name, .. } => Some(name.as_str()),
        _ => None,
    };
    for r in &commit_info.refs {
        let name = r.name();
        let style = match r {
            Ref::Branch { name, .. } if head_branch == Some(name.as_str()) => {
                filled_label_style(commit_info.line_color).bold()
            }
            Ref::Branch { .. } | Ref::RemoteBranch { .. } => {
                ref_label_style(commit_info.line_color)
            }
            Ref::Tag { .. } => ref_label_style(color_theme.list_ref_tag_fg),
            Ref::Stash { .. } => ref_label_style(color_theme.list_ref_stash_fg),
        };
        let icon = match r {
            Ref::Branch { .. } if commit_info.with_upstream.contains(&name) => Some(UPSTREAM_ICON),
            Ref::Branch { .. } => None,
            Ref::RemoteBranch { .. } => Some(REMOTE_BRANCH_ICON),
            Ref::Tag { .. } => Some(TAG_ICON),
            Ref::Stash { .. } => Some(STASH_ICON),
        };
        // stashes aren't searched
        let search = search.filter(|_| !matches!(r, Ref::Stash { .. }));
        spans.push(cap(LEFT_CAP, style));
        if let Some(icon) = icon {
            spans.push(Span::styled(format!("{icon} "), style));
        }
        spans.extend(highlighted_text(
            name,
            name.len(),
            style,
            search,
            options,
            color_theme,
        ));
        spans.push(cap(RIGHT_CAP, style));
        spans.push(Span::raw(" "));
    }
    spans
}

// The rounded end of a label in `style`, like the status bar's pills.
fn cap(symbol: &'static str, style: Style) -> Span<'static> {
    Span::styled(
        symbol,
        style
            .bg
            .map_or(Style::default(), |bg| Style::default().fg(bg)),
    )
}

// A ref label in the light shade of `color`, on a dark tint of it; not bold on the selected row
// either, whose subject is, as bold says what is checked out.
fn ref_label_style(color: Color) -> Style {
    match color {
        Color::Rgb(..) => Style::default()
            .not_bold()
            .fg(mixed(color, 6, LABEL_LIGHT))
            .bg(mixed(color, 2, INK)),
        // named colors cannot be tinted
        _ => filled_label_style(color).not_bold(),
    }
}

// A label filled with the light shade of `color`, its text dark.
fn filled_label_style(color: Color) -> Style {
    Style::default()
        .fg(LABEL_INK)
        .bg(mixed(color, 6, LABEL_LIGHT))
}

// `tenths` of `color`, the rest `base`; a named color stays as it is.
fn mixed(color: Color, tenths: u16, [br, bg, bb]: [u8; 3]) -> Color {
    let mix =
        |c: u8, base: u8| ((u16::from(c) * tenths + u16::from(base) * (10 - tenths)) / 10) as u8;
    match color {
        Color::Rgb(r, g, b) => Color::Rgb(mix(r, br), mix(g, bg), mix(b, bb)),
        _ => color,
    }
}

// The cells of the row's graph drawn at the start of `area`, leaving a column of right pad in it.
fn drawn_graph<'s>(
    state: &'s CommitListState,
    commit_info: &CommitInfo,
    area: Rect,
) -> &'s [PreparedImageCell] {
    let cells = state.prepared_image(commit_info.commit).cells();
    &cells[..cells.len().min(area.width.saturating_sub(1) as usize)]
}

// the dark text of a filled label, and what a label's tint is mixed with
const INK: [u8; 3] = [0x1E, 0x1E, 0x24];
const LABEL_INK: Color = Color::Rgb(INK[0], INK[1], INK[2]);
// what a label's color is mixed with to be readable, the color of the subjects
const LABEL_LIGHT: [u8; 3] = [0xCD, 0xD6, 0xF4];

// The widths of the graph with the subjects after it, the name, the hash and the date: the name,
// then the date, then the hash left out when the subject would be narrower than its minimum.
fn calc_cell_widths(
    area_width: u16,
    subject_min_width: u16,
    graph_width: u16,
    name_width: u16,
    date_width: u16,
) -> [Constraint; 4] {
    let pad = 2;
    let mut name_cell_width = name_width.saturating_add(pad);
    let mut hash_cell_width = short_hash_len() as u16 + pad;
    let mut date_cell_width = date_width.saturating_add(pad);

    // summed wider than the widths, which the config sets up to u16::MAX
    let mut total_width: u32 = [
        graph_width,
        subject_min_width,
        name_cell_width,
        hash_cell_width,
        date_cell_width,
    ]
    .into_iter()
    .map(u32::from)
    .sum();
    let area_width = u32::from(area_width);

    if total_width > area_width {
        total_width -= u32::from(name_cell_width);
        name_cell_width = 0;
    }
    if total_width > area_width {
        total_width -= u32::from(date_cell_width);
        date_cell_width = 0;
    }
    if total_width > area_width {
        hash_cell_width = 0;
    }
    [
        Constraint::Min(0),
        Constraint::Length(name_cell_width),
        Constraint::Length(hash_cell_width),
        Constraint::Length(date_cell_width),
    ]
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use crate::{
        color::GraphColorSet,
        config::{CoreConfig, GraphColorConfig, UiConfig},
        git::{Head, Repository},
        graph::{calc_graph, CellWidthType, GraphImageWidthMode, GraphStyle},
        keybind::KeyBind,
        protocol::ImageProtocol,
        view::ListRefreshViewContext,
    };

    use super::*;

    // The words of every label in the default colors are readable on it: a contrast of at least 4.5,
    // the least WCAG asks for text.
    #[test]
    fn test_ref_labels_are_readable() {
        let luminance = |color: Color| {
            let Color::Rgb(r, g, b) = color else {
                panic!("{color} is not RGB")
            };
            let [r, g, b] = [r, g, b].map(|c| {
                let c = f64::from(c) / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let theme = ColorTheme::default();
        let mut colors = vec![theme.list_ref_tag_fg, theme.list_ref_stash_fg];
        for color in GraphColorConfig::default().branches {
            colors.push(color.parse().unwrap());
        }
        for color in colors {
            for style in [ref_label_style(color), filled_label_style(color)] {
                let [text, fill] = [style.fg, style.bg].map(|c| luminance(c.unwrap()) + 0.05);
                let contrast = text.max(fill) / text.min(fill);
                assert!(contrast >= 4.5, "{color}, {style:?}: {contrast:.1}");
            }
        }
    }

    // The row of the selected commit among those shown, the first shown, and how many are.
    fn status(state: &CommitListState) -> (usize, usize, usize) {
        let cursor = state.cursor();
        (cursor.row().unwrap(), cursor.offset(), cursor.height())
    }

    // The search's message, and whether it found something.
    fn matched(state: &CommitListState) -> Option<(String, bool)> {
        let outcome = state.search_outcome()?;
        let found = matches!(outcome, SearchOutcome::Found { .. });
        Some((outcome.to_string(), found))
    }

    fn with_commit_list_state<R>(
        subjects: &[&str],
        f: impl FnOnce(&mut CommitListState<'_>) -> R,
    ) -> R {
        with_commit_list_state_and_protocol(subjects, ImageProtocol::Iterm2, f)
    }

    fn with_commit_list_state_and_protocol<R>(
        subjects: &[&str],
        image_protocol: ImageProtocol,
        f: impl FnOnce(&mut CommitListState<'_>) -> R,
    ) -> R {
        let commits = subjects
            .iter()
            .enumerate()
            .map(|(i, subject)| Commit {
                commit_hash: CommitHash::from(format!("{:040x}", i + 1).as_str()),
                subject: (*subject).into(),
                ..Commit::default()
            })
            .map(Arc::new)
            .collect();
        with_commit_list_state_of(commits, image_protocol, f)
    }

    fn with_commit_list_state_of<R>(
        commits: Vec<Arc<Commit>>,
        image_protocol: ImageProtocol,
        f: impl FnOnce(&mut CommitListState<'_>) -> R,
    ) -> R {
        let repository = Repository::new(
            PathBuf::new(),
            crate::git::GitFiles::default(),
            commits,
            FxHashMap::default(),
            Head::None,
        );
        let shown = repository.all_commits().len();
        let repository = Arc::new(repository);
        let graph = calc_graph(&repository, None, &Default::default());
        let graph_color_set = GraphColorSet::new(&GraphColorConfig::default());
        let image_params =
            crate::graph::ImageParams::new(&graph_color_set, CellWidthType::Double, false);
        let graph_image_manager = GraphImageManager::new(
            graph,
            image_params,
            CellWidthType::Double,
            GraphStyle::Rounded,
            GraphImageWidthMode::Compact,
            image_protocol,
        );
        // case-sensitive, as these tests search and toggle it
        let options = SearchOptions {
            smart_case: false,
            ..Default::default()
        };
        let mut state = CommitListState::new(
            &repository,
            graph_image_manager,
            Dimming::None,
            Rc::new(Cell::new(options)),
            0,
        );
        state.update_height(shown);
        f(&mut state)
    }

    // A key typed into the search, as the commit list's view does.
    fn type_key(state: &mut CommitListState<'_>, key: KeyEvent) {
        if state.query_mut().handle_key(key).is_some() {
            state.search_changed();
            // as a key acting on the matches waits for them
            state.finish_search();
        }
    }

    fn input_search_query(state: &mut CommitListState<'_>, query: &str) {
        state.start_search();
        for c in query.chars() {
            type_key(state, KeyEvent::from(KeyCode::Char(c)));
        }
    }

    fn apply_search(state: &mut CommitListState<'_>) {
        type_key(state, KeyEvent::from(KeyCode::Enter));
    }

    fn typed(state: &CommitListState<'_>) -> Option<String> {
        state.query().status_input().map(|(text, _)| text)
    }

    #[test]
    fn test_branch_and_its_upstream_show_as_one_label() {
        let commit = Commit::default();
        let target = commit.commit_hash.clone();
        let branch = |name: &str| Ref::Branch {
            name: name.into(),
            target: target.clone(),
        };
        let remote = |name: &str| Ref::RemoteBranch {
            name: name.into(),
            target: target.clone(),
        };
        let refs = [
            branch("master"),
            remote("origin/master"),
            remote("fork/master"),
            branch("feat"),
        ];
        let tracking = |upstream: &str| Tracking {
            upstream: upstream.into(),
            state: crate::git::TrackState::Counts {
                ahead: 0,
                behind: 0,
            },
        };
        let tracking: FxHashMap<String, Tracking> = [
            ("master".to_string(), tracking("origin/master")),
            // elsewhere
            ("feat".to_string(), tracking("origin/feat")),
        ]
        .into_iter()
        .collect();
        let info = CommitInfo::new(&commit, refs.iter().collect(), &tracking, true, Color::Red);
        let theme = ColorTheme::default();
        let label: String = refs_spans(&info, None, SearchOptions::default(), &Head::None, &theme)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        // another remote's branch isn't its upstream
        assert_eq!(
            label,
            format!(
                "{LEFT_CAP}{UPSTREAM_ICON} master{RIGHT_CAP} {LEFT_CAP}{REMOTE_BRANCH_ICON} fork/master{RIGHT_CAP} {LEFT_CAP}feat{RIGHT_CAP} "
            )
        );
    }

    #[test]
    fn test_rows_look_like_the_other_lists() {
        use ratatui::{backend::TestBackend, Terminal};

        use crate::test_support::ui::{
            assert_row_bg, assert_selected_keeps_text, column_of, find_row, panel_row, test_ctx,
        };

        let theme = ColorTheme::default();
        with_commit_list_state(&["first", "second"], |state| {
            for focused in [true, false] {
                let draw = |state: &mut CommitListState| {
                    // as the app does before drawing
                    state.ensure_visible_graph_uploaded();
                    let mut terminal = Terminal::new(TestBackend::new(60, 6)).unwrap();
                    terminal
                        .draw(|f| {
                            render_commit_list_panel(f, f.area(), state, &test_ctx(), focused)
                        })
                        .unwrap();
                    terminal.backend().buffer().clone()
                };
                state.select_next();
                let plain = draw(state);
                state.select_prev();
                let selected = draw(state);
                let y = find_row(&selected, "first");
                let row = panel_row(&selected, "Commits", y, 0);
                // the graph is images, drawn over the cells: from the space before the subject
                let x = column_of(&selected, y, "first") - 1;
                let text = Rect::new(x, y, row.right() - x, 1);
                assert_row_bg(&selected, text, theme.list_selected_bg);
                // not what goes with the subject, as bright as it on the selected row
                let subject = Rect::new(x, y, " first ".len() as u16, 1);
                assert_selected_keeps_text(&plain, &selected, subject);
                let hash = column_of(&selected, y, "0000000");
                let fg = |buf: &Buffer| buf[(hash, y)].fg;
                assert_eq!(fg(&plain), theme.list_hash_fg);
                assert_eq!(fg(&selected), theme.list_subject_fg);

                // a picked commit: across the row too
                state.toggle_visual();
                state.toggle_visual();
                state.select_next();
                let buf = draw(state);
                let text = Rect::new(x, y, row.right() - x, 1);
                assert_row_bg(&buf, text, theme.list_picked_bg);
                state.select_prev();
                state.clear_picks();
            }
        });
    }

    // A run of commits of one author or date shows it once, at its top; the first row on the screen
    // and the selected one show theirs too, and every author the search matches.
    #[test]
    fn test_repeated_authors_and_dates_show_once() {
        use crate::test_support::ui::{row_text, test_ctx};

        let commits = [("Ann", 3), ("Ann", 3), ("Ann", 2), ("Ben", 2), ("Ben", 2)];
        let commits = commits.iter().enumerate().map(|(i, (author, day))| {
            Arc::new(Commit {
                commit_hash: CommitHash::from(format!("{:040x}", i + 1).as_str()),
                author_name: (*author).into(),
                author_date: format!("2024-01-0{day}T12:00:00[UTC]").parse().unwrap(),
                ..Commit::default()
            })
        });
        with_commit_list_state_of(commits.collect(), ImageProtocol::Iterm2, |state| {
            // the author and the day shown on each row, "-" for none
            let shown = |state: &mut CommitListState, height: u16| {
                state.ensure_visible_graph_uploaded();
                let area = Rect::new(0, 0, 110, height);
                let mut buf = Buffer::empty(area);
                render_commit_list(&test_ctx(), area, &mut buf, state);
                let row = |y| {
                    let text = row_text(&buf, y);
                    let author = ["Ann", "Ben"].into_iter().find(|a| text.contains(a));
                    let day = ["01-02", "01-03"].into_iter().find(|d| text.contains(d));
                    format!("{} {}", author.unwrap_or("-"), day.unwrap_or("-"))
                };
                (0..height).map(row).collect::<Vec<_>>()
            };
            let whole = ["Ann 01-03", "- -", "- 01-02", "Ben -", "- -"];
            assert_eq!(shown(state, 5), whole);
            state.select_last();
            let last = ["Ann 01-03", "- -", "- 01-02", "Ben -", "Ben 01-02"];
            assert_eq!(shown(state, 5), last);
            // scrolled down
            assert_eq!(shown(state, 2), ["Ben 01-02", "Ben 01-02"]);
            state.select_prev();
            assert_eq!(shown(state, 2), ["Ben 01-02", "- -"]);

            state.select_first();
            state.start_search();
            for c in "nn".chars() {
                type_key(state, KeyEvent::from(KeyCode::Char(c)));
            }
            let searched = ["Ann 01-03", "Ann -", "Ann 01-02", "Ben -", "- -"];
            assert_eq!(shown(state, 5), searched);
        });
    }

    #[test]
    fn test_graph_diff_preserves_neighboring_cells_and_skips_unchanged_images() {
        for image_protocol in [
            ImageProtocol::Iterm2,
            ImageProtocol::Kitty,
            ImageProtocol::KittyUnicode(crate::protocol::Escapes::Direct),
            ImageProtocol::KittyUnicode(crate::protocol::Escapes::Tmux),
        ] {
            with_commit_list_state_and_protocol(&["first", "second"], image_protocol, |state| {
                state.ensure_visible_graph_uploaded();
                // Width 2 clips the image cells. Its escape sequence must not skip the next row.
                for width in [2, 10] {
                    let area = Rect::new(0, 0, width, 2);
                    let mut before = Buffer::empty(area);
                    let shown = state.shown_infos();
                    render_graph(&mut before, area, state, &shown);
                    let mut after = Buffer::empty(area);
                    render_graph(&mut after, area, state, &shown);
                    assert!(before.diff(&after).is_empty());

                    after[(width - 1, 0)].set_symbol("x");
                    after[(0, 1)].set_fg(Color::Red);
                    let positions: Vec<_> = before
                        .diff(&after)
                        .into_iter()
                        .map(|(x, y, _)| (x, y))
                        .collect();
                    assert_eq!(positions, vec![(width - 1, 0), (0, 1)]);
                }
            });
        }
    }

    #[test]
    fn test_subject_starts_right_after_its_rows_graph() {
        // "two" branches off beside "one", so its row's graph is wider
        let hash = |i: usize| CommitHash::from(format!("{i:040x}").as_str());
        let commit = |i, subject: &str, parents: Vec<CommitHash>| Commit {
            commit_hash: hash(i),
            subject: subject.into(),
            parent_commit_hashes: parents,
            ..Commit::default()
        };
        let commits = vec![
            commit(1, "one", vec![hash(3)]),
            commit(2, "two", vec![hash(3)]),
            commit(3, "three", vec![]),
        ];
        let repository = Arc::new(Repository::new(
            PathBuf::new(),
            crate::git::GitFiles::default(),
            commits.into_iter().map(Arc::new).collect(),
            FxHashMap::default(),
            Head::None,
        ));
        let graph = calc_graph(&repository, None, &Default::default());
        let graph_color_set = GraphColorSet::new(&GraphColorConfig::default());
        let image_params =
            crate::graph::ImageParams::new(&graph_color_set, CellWidthType::Double, false);
        let graph_image_manager = GraphImageManager::new(
            graph,
            image_params,
            CellWidthType::Double,
            GraphStyle::Rounded,
            GraphImageWidthMode::Compact,
            ImageProtocol::Iterm2,
        );
        let mut state = CommitListState::new(
            &repository,
            graph_image_manager,
            Dimming::None,
            Default::default(),
            0,
        );
        state.update_height(3);
        state.ensure_visible_graph_uploaded();
        let ctx = Rc::new(AppContext {
            keybind: KeyBind::new(None),
            core_config: CoreConfig::default(),
            ui_config: UiConfig::default(),
            color_theme: ColorTheme::default(),
            image_protocol: ImageProtocol::Iterm2,
            graph: Default::default(),
            running_tasks: Default::default(),
            key_names: Default::default(),
            layout: Default::default(),
            wrap: Default::default(),
            diff_layout: Default::default(),
            diff_options: Default::default(),
            usage: Default::default(),
            state_dir: None,
            search_options: Default::default(),
            pasting: Default::default(),
            now: std::time::Instant::now,
        });
        let area = Rect::new(0, 0, 60, 3);
        let mut buf = Buffer::empty(area);
        render_commit_list(&ctx, area, &mut buf, &mut state);

        let graph_widths: Vec<usize> = state
            .rows()
            .iter()
            .map(|commit| state.prepared_image(commit).cells().len())
            .collect();
        assert!(graph_widths[0] < graph_widths[1], "{graph_widths:?}");
        for (y, (subject, graph_width)) in
            ["one", "two", "three"].iter().zip(graph_widths).enumerate()
        {
            let row: Vec<&str> = (0..area.width)
                .map(|x| buf[(x, y as u16)].symbol())
                .collect();
            // one space between the graph and the subject, and no divider
            assert_eq!(row[graph_width], " ");
            assert_eq!(row[graph_width + 1..][..subject.len()].concat(), *subject);
            assert!(!row.contains(&"│"), "{row:?}");
        }
    }

    #[test]
    fn test_visual_selects_the_commits_between_the_ends() {
        with_commit_list_state(&["first", "second", "third"], |state| {
            state.toggle_visual();
            state.select_last();
            assert_eq!(state.picked_commit_hashes().len(), 3);
            // ending the visual selection keeps the commits picked
            state.toggle_visual();
            assert_eq!(state.picked_commit_hashes().len(), 3);

            // a new visual selection keeps the commits picked before it
            state.select_first();
            state.toggle_visual();
            assert_eq!(state.picked_commit_hashes().len(), 3);
            state.toggle_visual();

            state.clear_picks();
            state.select_first();
            state.toggle_visual();
            state.toggle_visual();
            assert_eq!(state.picked_commit_hashes().len(), 1);
            state.select_next();
            state.toggle_visual();
            state.toggle_visual();
            assert_eq!(state.picked_commit_hashes().len(), 2);

            state.clear_picks();
            assert!(state.picked_commit_hashes().is_empty());
        });
    }

    #[test]
    fn test_pick_refresh_preserves_loaded_hashes_and_drops_missing_hashes() {
        let context = with_commit_list_state(&["first", "second"], |state| {
            state.toggle_visual();
            state.select_next();
            state.toggle_visual();
            ListRefreshViewContext::from(&*state)
        });
        assert_eq!(context.picked.len(), 2);

        with_commit_list_state(&["first", "second"], |state| {
            state.restore_picks(context.picked.clone());
            assert_eq!(state.picked_commit_hashes(), context.picked.as_slice());
        });
        with_commit_list_state(&["first"], |state| {
            state.restore_picks(context.picked);
            assert_eq!(state.picked_commit_hashes().len(), 1);
        });
    }

    #[test]
    fn test_pick_only_changes_row_colors() {
        with_commit_list_state(&["first", "second", "third"], |state| {
            let ui_config = UiConfig::default();
            let ctx = Rc::new(AppContext {
                keybind: KeyBind::new(None),
                core_config: CoreConfig::default(),
                ui_config,
                color_theme: ColorTheme::default(),
                image_protocol: ImageProtocol::Iterm2,
                graph: Default::default(),
                running_tasks: Default::default(),
                key_names: Default::default(),
                layout: Default::default(),
                wrap: Default::default(),
                diff_layout: Default::default(),
                diff_options: Default::default(),
                usage: Default::default(),
                state_dir: None,
                search_options: Default::default(),
                pasting: Default::default(),
                now: std::time::Instant::now,
            });
            let area = Rect::new(0, 0, 80, 3);
            state.update_height(3);
            state.ensure_visible_graph_uploaded();
            let mut before = Buffer::empty(area);
            render_commit_list(&ctx, area, &mut before, state);
            // where a subject starts, after the graph: its first letter
            let subject =
                |buf: &Buffer, y, first| (0..area.width).find(|&x| buf[(x, y)].symbol() == first);
            let x = subject(&before, 0, "f").unwrap();

            // pick the first commit, then move the cursor away from it
            state.toggle_visual();
            state.toggle_visual();
            state.select_next();
            let mut after = Buffer::empty(area);
            render_commit_list(&ctx, area, &mut after, state);

            // the graph is unchanged, the text of the picked row is recolored
            assert_eq!(after[(0, 0)], before[(0, 0)]);
            assert_eq!(after[(x, 0)].bg, ctx.color_theme.list_picked_bg);
            assert_eq!(after[(x, 0)].fg, ctx.color_theme.list_picked_fg);
            for x in 0..area.width {
                assert_eq!(after[(x, 0)].symbol(), before[(x, 0)].symbol());
            }

            // while selecting, the cursor row is picked too
            state.toggle_visual();
            let mut visual = Buffer::empty(area);
            render_commit_list(&ctx, area, &mut visual, state);
            let x = subject(&visual, 1, "s").unwrap();
            assert_eq!(visual[(x, 1)].bg, ctx.color_theme.list_picked_bg);
        });
    }

    #[test]
    fn test_resize_to_fit_all_commits_preserves_selection() {
        with_commit_list_state(&["first", "second"], |state| {
            for height in [2, 3] {
                state.update_height(1);
                state.select_last();
                assert_eq!(status(state), (0, 1, 1));
                state.update_height(height);
                assert_eq!(status(state), (1, 0, height));
            }
        });
    }

    #[test]
    fn test_scrolloff_keeps_context_for_selection_and_single_row_scrolling() {
        with_commit_list_state(&["commit"; 12], |state| {
            state.scrolloff = 2;
            state.update_height(6);

            for _ in 0..4 {
                state.select_next();
            }
            assert_eq!(status(state), (3, 1, 6));

            state.select_prev();
            state.select_prev();
            assert_eq!(status(state), (2, 0, 6));

            state.select_in_view(7);
            assert_eq!(status(state), (3, 4, 6));
            state.scroll_down();
            assert_eq!(status(state), (2, 5, 6));
            state.scroll_up();
            assert_eq!(status(state), (3, 4, 6));

            state.select_last();
            assert_eq!(status(state), (5, 6, 6));
            state.select_prev();
            assert_eq!(status(state), (4, 6, 6));
        });
    }

    #[test]
    fn test_scrolloff_is_limited_by_list_height() {
        with_commit_list_state(&["commit"; 8], |state| {
            state.scrolloff = 10;
            state.update_height(2);

            state.select_next();
            state.select_next();
            assert_eq!(status(state), (1, 1, 2));

            state.select_in_view(6);
            state.restore_selected_row(1);
            assert_eq!(status(state), (1, 5, 2));
        });
    }

    #[test]
    fn test_page_scrolloff_keeps_context_until_final_page() {
        with_commit_list_state(&["commit"; 30], |state| {
            state.scrolloff = 2;
            state.update_height(10);

            // a page each, the selection out of the 2 rows at the top, like vim's
            state.scroll_pages(UserEvent::PageDown);
            assert_eq!(status(state), (2, 10, 10));
            state.scroll_pages(UserEvent::PageDown);
            assert_eq!(status(state), (2, 20, 10));
            state.scroll_pages(UserEvent::PageDown);
            assert_eq!(status(state), (9, 20, 10));
            state.scroll_pages(UserEvent::PageDown);
            assert_eq!(status(state), (9, 20, 10));

            state.scroll_pages(UserEvent::PageUp);
            assert_eq!(status(state), (7, 10, 10));
            state.scroll_pages(UserEvent::PageUp);
            assert_eq!(status(state), (7, 0, 10));
            state.scroll_pages(UserEvent::PageUp);
            assert_eq!(status(state), (0, 0, 10));
        });
    }

    #[test]
    fn test_half_page_jumps_then_scrolls() {
        with_commit_list_state(&["commit"; 26], |state| {
            state.scrolloff = 2;
            state.update_height(10);
            state.select_in_view(12);
            assert_eq!(status(state), (7, 5, 10));

            // the list scrolls with the selection, which keeps its row, like vim's
            state.scroll_pages(UserEvent::HalfPageDown);
            assert_eq!(status(state), (7, 10, 10));
            state.scroll_pages(UserEvent::HalfPageDown);
            assert_eq!(status(state), (7, 15, 10));
            // at the end the list stops, the selection going on to the last commit
            state.scroll_pages(UserEvent::HalfPageDown);
            assert_eq!(status(state), (9, 16, 10));
            // back up, out of the 2 rows at the bottom
            state.scroll_pages(UserEvent::HalfPageUp);
            assert_eq!(status(state), (7, 11, 10));
        });
    }

    #[test]
    fn test_full_page_scroll_reaches_last_commit_after_final_page() {
        with_commit_list_state(&["commit"; 25], |state| {
            state.scrolloff = 2;
            state.update_height(10);
            state.select_in_view(12);

            state.scroll_pages(UserEvent::PageDown);
            assert_eq!(status(state), (7, 15, 10));
            state.scroll_pages(UserEvent::PageDown);
            assert_eq!(status(state), (9, 15, 10));
        });
    }

    #[test]
    fn test_refresh_restores_selected_row_with_scrolloff() {
        with_commit_list_state(&["commit"; 30], |state| {
            state.scrolloff = 2;
            state.update_height(10);
            state.select_in_view(15);
            // at the row a reload restores it to
            state.restore_selected_row(2);
            assert_eq!(status(state), (2, 13, 10));

            state.restore_selected_row(7);
            assert_eq!(status(state), (7, 8, 10));
            assert_eq!(state.cursor.selected(), 15);
        });
    }

    #[test]
    fn test_zero_scrolloff_preserves_page_scroll_behavior() {
        with_commit_list_state(&["commit"; 25], |state| {
            state.update_height(10);
            state.select_in_view(12);
            // at the row a reload restores it to
            state.restore_selected_row(0);
            assert_eq!(status(state), (0, 12, 10));

            state.scroll_pages(UserEvent::PageDown);
            assert_eq!(status(state), (7, 15, 10));
            state.scroll_pages(UserEvent::PageDown);
            assert_eq!(status(state), (9, 15, 10));
        });
    }

    #[test]
    fn test_search_moves_the_selection_without_scrolling_to_a_match_in_view() {
        let mut subjects: Vec<String> = (0..30).map(|i| format!("commit {i}")).collect();
        subjects[3] = "target above".into();
        subjects[20] = "target shown".into();
        subjects[25] = "target below".into();
        let subjects: Vec<&str> = subjects.iter().map(String::as_str).collect();
        with_commit_list_state(&subjects, |state| {
            state.scrolloff = 2;
            state.update_height(10);
            state.select_in_view(15);
            // at the row a reload restores it to
            state.restore_selected_row(2);
            assert_eq!(status(state), (2, 13, 10));

            // a match already shown: the list stays where it is
            input_search_query(state, "target");
            apply_search(state);
            assert_eq!(state.cursor.selected(), 20);
            assert_eq!(status(state), (7, 13, 10));

            // past the rows shown: as little scrolling as shows it, with the scrolloff under it
            state.select_next_match(Toward::Next);
            assert_eq!(state.cursor.selected(), 25);
            assert_eq!(status(state), (7, 18, 10));

            // and above them, with the scrolloff over it
            state.select_next_match(Toward::Next);
            assert_eq!(state.cursor.selected(), 3);
            assert_eq!(status(state), (2, 1, 10));
        });
    }

    #[test]
    fn test_restore_search_recalculates_matches_with_applied_options() {
        let (context, options) = with_commit_list_state(&["Fix parser", "other"], |state| {
            input_search_query(state, "fx");
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            {
                let mut options = state.search_options.get();
                options.fuzzy = !options.fuzzy;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            apply_search(state);

            (
                state.search_refresh_context().unwrap(),
                state.search_options(),
            )
        });

        assert_eq!(context, SearchRefreshContext { query: "fx".into() });
        assert_eq!(
            options,
            SearchOptions {
                target: SearchTarget::All,
                smart_case: true,
                fuzzy: true,
            }
        );

        with_commit_list_state(&["unrelated", "FIX new", "fix parser"], |state| {
            // the app's, which a reload keeps, see `AppContext::search_options`
            state.search_options.set(options);
            state.restore_search(&context);
            state.finish_search();

            assert_eq!(state.search_refresh_context(), Some(context.clone()));
            assert_eq!(state.rows()[state.cursor.selected()].subject, "unrelated");

            state.select_next_match(Toward::Next);
            assert_eq!(
                matched(state),
                Some(("Match 1 of 2 (query: \"fx\")".into(), true))
            );
            assert_eq!(state.rows()[state.cursor.selected()].subject, "FIX new");

            state.select_next_match(Toward::Next);
            assert_eq!(
                matched(state),
                Some(("Match 2 of 2 (query: \"fx\")".into(), true))
            );
            assert_eq!(state.rows()[state.cursor.selected()].subject, "fix parser");
        });
    }

    #[test]
    fn test_restore_search_keeps_selected_match_position() {
        let context = with_commit_list_state(&["fix"], |state| {
            input_search_query(state, "fix");
            apply_search(state);
            state.search_refresh_context().unwrap()
        });

        with_commit_list_state(&["first", "second", "fix", "last"], |state| {
            state.update_height(2);
            state.select_in_view(2);
            assert_eq!(status(state), (1, 1, 2));

            state.restore_search(&context);

            state.finish_search();

            assert_eq!(status(state), (1, 1, 2));
            assert_eq!(
                matched(state),
                Some(("Match 1 of 1 (query: \"fix\")".into(), true))
            );
        });
    }

    #[test]
    fn test_search_options_are_reused_for_next_search() {
        with_commit_list_state(&["FIX"], |state| {
            input_search_query(state, "fix");
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            apply_search(state);
            state.cancel_search();

            input_search_query(state, "fix");
            apply_search(state);

            assert_eq!(
                matched(state),
                Some(("Match 1 of 1 (query: \"fix\")".into(), true))
            );
        });
    }

    // A query typed on looks again only at the commits the one before matched; its matches are
    // those a search from scratch finds, matching as it is or fuzzy, ignoring case or not.
    #[test]
    fn test_search_typed_on_matches_as_from_scratch() {
        let subjects = [
            "Fix parser",
            "fix graph",
            "FIX tests",
            "feature x",
            "fixup! parser",
            "refix",
            "fx",
            "",
        ];
        with_commit_list_state(&subjects, |state| {
            for fuzzy in [false, true] {
                if state.search_options().fuzzy != fuzzy {
                    {
                        let mut options = state.search_options.get();
                        options.fuzzy = !options.fuzzy;
                        state.search_options.set(options);
                        state.search_changed();
                    }
                    // as a key acting on the matches waits for them
                    state.finish_search();
                }
                for query in ["fix p", "FIx", "fx", "fixup", "parser"] {
                    state.cancel_search();
                    state.start_search();
                    for c in query.chars() {
                        type_key(state, KeyEvent::from(KeyCode::Char(c)));
                        let typed = state.search_matches.clone();
                        // from scratch
                        state.searched = None;
                        state.search_changed();
                        state.finish_search();
                        assert_eq!(typed, state.search_matches, "{query:?} fuzzy {fuzzy}");
                    }
                    // a key deleted: looked at in all commits again
                    type_key(state, KeyEvent::from(KeyCode::Backspace));
                    let typed = state.search_matches.clone();
                    state.searched = None;
                    state.search_changed();
                    state.finish_search();
                    assert_eq!(typed, state.search_matches, "{query:?} backspace");
                }
            }
        });
    }

    #[test]
    fn test_resume_search_preserves_query_options_matches_and_view_position() {
        with_commit_list_state(&["other", "Fix parser", "FIX graph", "last"], |state| {
            state.update_height(2);
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            {
                let mut options = state.search_options.get();
                options.fuzzy = !options.fuzzy;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            {
                let mut options = state.search_options.get();
                options.target = options.target.next();
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            input_search_query(state, "fx");
            type_key(state, KeyEvent::from(KeyCode::Left));
            apply_search(state);
            state.select_next_match(Toward::Next);

            let options = state.search_options();
            let position = status(state);
            let result = matched(state);
            let matches = state.search_matches.clone();
            assert_eq!(result, Some(("Match 2 of 2 (query: \"fx\")".into(), true)));

            state.start_search();

            assert_eq!(typed(state), Some("/fx".into()));
            assert_eq!(state.query().status_input().unwrap().1, 3);
            assert_eq!(state.search_options(), options);
            assert_eq!(status(state), position);
            assert_eq!(state.search_matches, matches);

            apply_search(state);
            assert_eq!(matched(state), result);
            assert_eq!(status(state), position);
        });
    }

    #[test]
    fn test_resume_search_edits_from_current_selection() {
        with_commit_list_state(
            &["fix parser older", "fix graph", "fix parser newer"],
            |state| {
                input_search_query(state, "fix");
                apply_search(state);
                state.select_next_match(Toward::Next);
                assert_eq!(state.cursor.selected(), 1);

                state.start_search();
                for c in " parser".chars() {
                    type_key(state, KeyEvent::from(KeyCode::Char(c)));
                }
                assert_eq!(state.cursor.selected(), 2);
                assert!(!state.search_matches[1]);
                assert!(state.search_matches[2]);

                type_key(state, KeyEvent::from(KeyCode::Backspace));
                assert_eq!(typed(state), Some("/fix parse".into()));
                apply_search(state);
                assert_eq!(
                    matched(state),
                    Some(("Match 2 of 2 (query: \"fix parse\")".into(), true))
                );
            },
        );
    }

    #[test]
    fn test_resume_search_does_not_move_selection_off_an_unmatched_commit() {
        with_commit_list_state(&["fix", "other", "fix again"], |state| {
            input_search_query(state, "fix");
            apply_search(state);
            state.select_next();
            let position = status(state);
            let result = matched(state);

            state.start_search();
            apply_search(state);

            assert_eq!(status(state), position);
            assert_eq!(state.cursor.selected(), 1);
            assert_eq!(matched(state), result);
        });
    }

    #[test]
    fn test_resume_search_without_matches_can_be_corrected() {
        with_commit_list_state(&["fix", "other"], |state| {
            input_search_query(state, "fixx");
            apply_search(state);
            let result = matched(state);

            state.start_search();
            assert_eq!(typed(state), Some("/fixx".into()));
            apply_search(state);
            assert_eq!(matched(state), result);

            state.start_search();
            type_key(state, KeyEvent::from(KeyCode::Backspace));
            apply_search(state);
            assert_eq!(
                matched(state),
                Some(("Match 1 of 1 (query: \"fix\")".into(), true))
            );
        });
    }

    #[test]
    fn test_cancel_resumed_search_starts_next_search_empty() {
        with_commit_list_state(&["fix", "other"], |state| {
            input_search_query(state, "fix");
            apply_search(state);
            state.start_search();
            state.cancel_search();

            assert!(!state.search_applied() && !state.is_typing_search());
            assert!(state.search_matches.iter().all(|m| !m));
            state.start_search();
            assert_eq!(typed(state), Some("/".into()));
        });
    }

    #[test]
    fn test_clear_resumed_query_clears_matches_and_applies_inactive_search() {
        for fuzzy in [false, true] {
            with_commit_list_state(&["fix", "other"], |state| {
                if fuzzy {
                    {
                        let mut options = state.search_options.get();
                        options.fuzzy = !options.fuzzy;
                        state.search_options.set(options);
                        state.search_changed();
                    }
                    // as a key acting on the matches waits for them
                    state.finish_search();
                }
                input_search_query(state, "fix");
                apply_search(state);
                state.start_search();
                type_key(
                    state,
                    KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
                );

                assert_eq!(typed(state), Some("/".into()));
                assert!(state.search_matches.iter().all(|m| !m));
                apply_search(state);
                assert!(!state.search_applied() && !state.is_typing_search());
                assert_eq!(matched(state), None);

                state.start_search();
                assert_eq!(typed(state), Some("/".into()));
                type_key(state, KeyEvent::from(KeyCode::Char('o')));
                apply_search(state);
                assert_eq!(
                    matched(state),
                    Some(("Match 1 of 1 (query: \"o\")".into(), true))
                );
            });
        }
    }

    #[test]
    fn test_search_query_cursor_byte_index_tracks_unicode_input() {
        let query = "a界e\u{301}👩‍💻";
        with_commit_list_state(&[query], |state| {
            input_search_query(state, query);
            type_key(state, KeyEvent::from(KeyCode::Home));

            for before in ["", "a", "a界", "a界e\u{301}", query] {
                let (message, index) = state.query().status_input().unwrap();
                assert_eq!(&message[..index], format!("/{before}"));
                assert_eq!(message, format!("/{query}"));
                type_key(state, KeyEvent::from(KeyCode::Right));
            }
        });
    }

    #[test]
    fn test_resume_search_moves_cursor_to_end_of_long_unicode_query() {
        let query = "検索".repeat(40);
        with_commit_list_state(&[query.as_str()], |state| {
            input_search_query(state, &query);
            type_key(state, KeyEvent::from(KeyCode::Home));
            apply_search(state);

            state.start_search();
            assert_eq!(typed(state), Some(format!("/{query}")));
            assert_eq!(state.query().status_input().unwrap().1, query.len() + 1);
            type_key(state, KeyEvent::from(KeyCode::Char('追')));
            assert_eq!(typed(state), Some(format!("/{query}追")));
        });
    }

    #[test]
    fn test_search_options_can_be_changed_before_search() {
        with_commit_list_state(&["FIX"], |state| {
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            input_search_query(state, "fix");
            apply_search(state);

            assert_eq!(
                matched(state),
                Some(("Match 1 of 1 (query: \"fix\")".into(), true))
            );
        });
    }

    #[test]
    fn test_search_option_string_after_toggles() {
        with_commit_list_state(&["fix"], |state| {
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            assert_eq!(
                state
                    .search_options()
                    .status_string(crate::search::SearchKind::Commits),
                "[all] [smart-case] [substring]"
            );
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            assert_eq!(
                state
                    .search_options()
                    .status_string(crate::search::SearchKind::Commits),
                "[all] [case-sensitive] [substring]"
            );
            {
                let mut options = state.search_options.get();
                options.fuzzy = !options.fuzzy;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            assert_eq!(
                state
                    .search_options()
                    .status_string(crate::search::SearchKind::Commits),
                "[all] [case-sensitive] [fuzzy]"
            );
            {
                let mut options = state.search_options.get();
                options.fuzzy = !options.fuzzy;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            assert_eq!(
                state
                    .search_options()
                    .status_string(crate::search::SearchKind::Commits),
                "[all] [case-sensitive] [substring]"
            );
            {
                let mut options = state.search_options.get();
                options.target = options.target.next();
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            assert_eq!(
                state
                    .search_options()
                    .status_string(crate::search::SearchKind::Commits),
                "[subject] [case-sensitive] [substring]"
            );
        });
    }

    #[test]
    fn test_search_target_matches_only_the_selected_field() {
        let commit = Commit {
            commit_hash: CommitHash::from("abcdef0123456789abcdef0123456789abcdef01"),
            subject: "subject-match".into(),
            body: "first line\nBody-Match".into(),
            author_name: "author-match".into(),
            ..Commit::default()
        };
        let reference = Ref::Branch {
            name: "ref-match".into(),
            target: commit.commit_hash.clone(),
        };
        let stash = Ref::Stash {
            name: "stash@{0}".into(),
            message: "stash-match".into(),
            target: commit.commit_hash.clone(),
        };
        let hash = commit.commit_hash.clone();
        let refs = [(hash, vec![reference, stash])].into_iter().collect();
        let repository = Repository::new(
            PathBuf::new(),
            crate::git::GitFiles::default(),
            vec![],
            refs,
            Head::None,
        );
        let cases = [
            (SearchTarget::All, "subject-match", true),
            (SearchTarget::All, "author-match", true),
            (SearchTarget::All, "ref-match", true),
            (SearchTarget::All, "abcdef0", true),
            (SearchTarget::All, "stash@", false),
            (SearchTarget::Subject, "subject-match", true),
            (SearchTarget::Subject, "author-match", false),
            (SearchTarget::All, "body-match", true),
            (SearchTarget::Body, "body-match", true),
            (SearchTarget::Body, "subject-match", false),
            (SearchTarget::Subject, "body-match", false),
            (SearchTarget::Author, "author-match", true),
            (SearchTarget::Author, "ref-match", false),
            (SearchTarget::Ref, "ref-match", true),
            (SearchTarget::Ref, "abcdef0", false),
            (SearchTarget::Hash, "abcdef0", true),
            // the whole hash, as the blame and the timeline search it: a pasted one finds it
            (
                SearchTarget::Hash,
                "abcdef0123456789abcdef0123456789abcdef01",
                true,
            ),
            (SearchTarget::Hash, "89abcdef01", true),
            (SearchTarget::Hash, "subject-match", false),
        ];
        for (target, query, expected) in cases {
            let options = SearchOptions {
                target,
                ..Default::default()
            };
            assert_eq!(
                commit_matches(&repository, &commit, query, options),
                expected,
                "{target:?}: {query}"
            );
        }
    }

    #[test]
    fn test_matches_highlight_whole_chars() {
        let theme = ColorTheme::default();
        let highlight = |text: &str, width: usize, query: &str, fuzzy: bool| {
            let options = SearchOptions {
                fuzzy,
                ..Default::default()
            };
            highlighted_cut(text, width, Style::default(), Some(query), options, &theme)
                .iter()
                .filter(|span| span.style.bg == Some(theme.list_match_bg))
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        // fuzzy, by chars, not bytes
        assert_eq!(highlight("Müller", 10, "ül", true), "ül");
        // cut with an ellipsis, the match within what is shown
        assert_eq!(highlight("Müller Straße", 6, "ller", false), "l");
        // an escape code after the cut doesn't move it off a char boundary
        assert_eq!(highlight("abcdé\x1b[mxyz", 5, "abc", false), "ab");
        // a tab counts its four columns, the match after it highlighted as drawn
        let cut = |text: &str, width: usize| {
            highlighted_cut(
                text,
                width,
                Style::default(),
                None,
                Default::default(),
                &theme,
            )
            .iter()
            .map(|span| span.content.to_string())
            .collect::<String>()
        };
        assert_eq!(cut("a\tb", 6), "a    b");
        assert_eq!(cut("a\tbcdef", 6), "a...");
        assert_eq!(highlight("a\tbc", 10, "b", false), "b");
    }

    #[test]
    fn test_applied_search_target_toggle_recalculates_matches() {
        with_commit_list_state(&["fix", "other"], |state| {
            input_search_query(state, "fix");
            apply_search(state);

            {
                let mut options = state.search_options.get();
                options.target = options.target.next();
                state.search_options.set(options);
                state.search_changed();
            }

            // as a key acting on the matches waits for them

            state.finish_search();
            assert_eq!(state.search_options().target, SearchTarget::Subject);
            assert_eq!(
                matched(state),
                Some(("Match 1 of 1 (query: \"fix\")".into(), true))
            );

            {
                let mut options = state.search_options.get();
                options.target = options.target.next();
                state.search_options.set(options);
                state.search_changed();
            }

            // as a key acting on the matches waits for them

            state.finish_search();
            assert_eq!(state.search_options().target, SearchTarget::Body);
            assert_eq!(
                matched(state),
                Some(("No matches found (query: \"fix\")".into(), false))
            );
        });
    }

    // Typed into, the search runs once typing settles, on another thread: none runs for each key,
    // and a change meanwhile stops the one running for the query before.
    #[test]
    fn test_search_runs_once_typing_settles() {
        with_commit_list_state(&["other", "fix parser"], |state| {
            let ec = crate::event::EventController::without_terminal();
            let started = Instant::now();
            state.start_search();
            for c in "fix".chars() {
                state
                    .query_mut()
                    .handle_key(KeyEvent::from(KeyCode::Char(c)));
                state.search_changed();
            }
            let due = state.search_due().expect("waiting for typing to settle");
            assert!(due >= started + SEARCH_SETTLES_AFTER);
            // before it is due, drawing starts nothing; due far off, however slow the test runs
            state.settle_search(Some(0), started + Duration::from_secs(3600));
            assert!(!state.poll_search(&ec.sender(), false));
            assert!(matches!(state.search_run, SearchRun::Settling { .. }));
            // a key acting on the matches starts it at once, maybe done already
            state.poll_search(&ec.sender(), true);
            assert!(!matches!(state.search_run, SearchRun::Settling { .. }));
            // one still running, however fast the machine is
            let job = Job::read(ec.sender(), |cancel| {
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                vec![]
            });
            let running = job.cancel_of();
            state.search_run = SearchRun::Running {
                from: Some(0),
                searched: None,
                job,
            };
            // typed on: the one running stops
            state
                .query_mut()
                .handle_key(KeyEvent::from(KeyCode::Char(' ')));
            state.search_changed();
            assert!(running.is_cancelled());
            state.finish_search();
            assert_eq!(state.rows()[state.cursor.selected()].subject, "fix parser");
            assert!(!state.is_search_pending());
        });
    }

    // Kept with enter before its matches are found, the search says neither that there are none
    // nor how many the query before matched.
    #[test]
    fn test_search_kept_before_it_ran_says_it_is_searching() {
        with_commit_list_state(&["other", "fix parser"], |state| {
            let searching = |query: &str| Some((format!("Searching (query: \"{query}\")"), false));
            let press = |state: &mut CommitListState<'_>, code: KeyCode| {
                if state.query_mut().handle_key(KeyEvent::from(code)).is_some() {
                    state.search_changed();
                }
            };
            state.start_search();
            press(state, KeyCode::Char('r'));
            press(state, KeyCode::Enter);
            assert_eq!(matched(state), searching("r"));
            state.finish_search();
            let found = ("Match 1 of 2 (query: \"r\")".into(), true);
            assert_eq!(matched(state), Some(found));

            // typed on from there
            state.start_search();
            press(state, KeyCode::Char('s'));
            press(state, KeyCode::Enter);
            assert_eq!(matched(state), searching("rs"));
            state.finish_search();
            let found = ("Match 1 of 1 (query: \"rs\")".into(), true);
            assert_eq!(matched(state), Some(found));
        });
    }

    #[test]
    fn test_applied_search_options_keep_selected_match() {
        with_commit_list_state(&["FIX", "fix"], |state| {
            input_search_query(state, "fix");
            apply_search(state);
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();

            assert_eq!(state.rows()[state.cursor.selected()].subject, "fix");
            assert_eq!(
                matched(state),
                Some(("Match 2 of 2 (query: \"fix\")".into(), true))
            );
        });
    }

    #[test]
    fn test_applied_search_options_select_next_match() {
        with_commit_list_state(&["FIX", "fix"], |state| {
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            input_search_query(state, "fix");
            apply_search(state);
            {
                let mut options = state.search_options.get();
                options.smart_case = !options.smart_case;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();

            assert_eq!(state.rows()[state.cursor.selected()].subject, "fix");
            assert_eq!(
                matched(state),
                Some(("Match 1 of 1 (query: \"fix\")".into(), true))
            );
        });
    }

    #[test]
    fn test_applied_search_options_keep_selection_when_no_matches() {
        with_commit_list_state(&["fix", "other"], |state| {
            {
                let mut options = state.search_options.get();
                options.fuzzy = !options.fuzzy;
                state.search_options.set(options);
                state.search_changed();
            }
            // as a key acting on the matches waits for them
            state.finish_search();
            input_search_query(state, "fx");
            apply_search(state);
            let selected = state.cursor.selected();

            {
                let mut options = state.search_options.get();
                options.fuzzy = !options.fuzzy;
                state.search_options.set(options);
                state.search_changed();
            }

            // as a key acting on the matches waits for them

            state.finish_search();

            assert_eq!(state.cursor.selected(), selected);
            assert_eq!(
                matched(state),
                Some(("No matches found (query: \"fx\")".into(), false))
            );
        });
    }

    #[test]
    fn test_calc_cell_widths_all_columns() {
        let area_width = 80;
        let subject_min_width = 20;
        let graph_width = 6;
        let name_width = 10;
        let date_width = 15;
        let actual = calc_cell_widths(
            area_width,
            subject_min_width,
            graph_width,
            name_width,
            date_width,
        );

        let expected = [
            Constraint::Min(0),     // Graph and subject
            Constraint::Length(12), // Name (10 + 2 pad)
            Constraint::Length(9),  // Hash (7 + 2 pad)
            Constraint::Length(17), // Date (15 + 2 pad)
        ];
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_calc_cell_widths_of_the_widest_config() {
        // the widths a config can set, at their most: the columns that don't fit are left out
        let actual = calc_cell_widths(80, u16::MAX, 6, u16::MAX, u16::MAX);
        let expected = [
            Constraint::Min(0), // Graph and subject
            Constraint::Length(0),
            Constraint::Length(0),
            Constraint::Length(0),
        ];
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_calc_cell_width_all_columns_small_area_remove_name_date_hash() {
        let area_width = 30;
        let subject_min_width = 20;
        let graph_width = 6;
        let name_width = 10;
        let date_width = 15;
        let actual = calc_cell_widths(
            area_width,
            subject_min_width,
            graph_width,
            name_width,
            date_width,
        );

        // Graph + Subject + Hash = 6 + 20 + 9 = 35 > 30
        // => Name, Date, and Hash are removed
        let expected = [
            Constraint::Min(0),    // Graph and subject
            Constraint::Length(0), // Name removed
            Constraint::Length(0), // Hash removed
            Constraint::Length(0), // Date removed
        ];
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_calc_cell_width_all_columns_small_area_remove_name_date() {
        let area_width = 40;
        let subject_min_width = 20;
        let graph_width = 6;
        let name_width = 10;
        let date_width = 15;
        let actual = calc_cell_widths(
            area_width,
            subject_min_width,
            graph_width,
            name_width,
            date_width,
        );

        // Graph + Subject + Hash = 6 + 20 + 9 = 35
        // Graph + Subject + Date + Hash = 6 + 20 + 17 + 9 = 52 > 40
        // => Name and Date are removed
        let expected = [
            Constraint::Min(0),    // Graph and subject
            Constraint::Length(0), // Name removed
            Constraint::Length(9), // Hash (7 + 2 pad)
            Constraint::Length(0), // Date removed
        ];
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_calc_cell_width_all_columns_small_area_remove_name() {
        let area_width = 60;
        let subject_min_width = 20;
        let graph_width = 6;
        let name_width = 10;
        let date_width = 15;
        let actual = calc_cell_widths(
            area_width,
            subject_min_width,
            graph_width,
            name_width,
            date_width,
        );

        // Graph + Subject + Date + Hash = 6 + 20 + 17 + 9 = 52 <= 60
        // Graph + Subject + Name + Date + Hash = 6 + 20 + 12 + 17 + 9 = 64 > 60
        // => Name is removed
        let expected = [
            Constraint::Min(0),     // Graph and subject
            Constraint::Length(0),  // Name removed
            Constraint::Length(9),  // Hash (7 + 2 pad)
            Constraint::Length(17), // Date (15 + 2 pad)
        ];
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_visual_selection_follows_the_cursor_back() {
        let subjects = ["a", "b", "c", "d", "e", "f"];
        with_commit_list_state(&subjects, |state| {
            let picked = |state: &CommitListState| -> Vec<String> {
                let subjects = state.picked_commit_hashes().iter().map(|hash| {
                    let commit = state.rows().iter().find(|c| c.commit_hash == *hash);
                    commit.unwrap().subject.clone()
                });
                subjects.collect()
            };
            // f picked on its own first, kept by the selection after it
            state.select_last();
            state.toggle_visual();
            state.toggle_visual();
            state.select_first();
            // moving back unpicks what the selection went over, like lazygit
            state.toggle_visual();
            (0..3).for_each(|_| state.select_next());
            assert_eq!(picked(state), ["f", "a", "b", "c", "d"]);
            (0..2).for_each(|_| state.select_prev());
            assert_eq!(picked(state), ["f", "a", "b"]);
            state.toggle_visual();
            assert_eq!(picked(state), ["f", "a", "b"]);
        });
    }
}
