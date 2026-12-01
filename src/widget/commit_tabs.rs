use std::{collections::BTreeSet, ops::RangeInclusive, rc::Rc, sync::Arc, time::Instant};

use rustc_hash::FxHashSet;

use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph, Widget},
};

use crate::path_tree::{FileTree, FileTreeRow, RowKind};
use crate::widget::tree_query::Toward;
use crate::{
    background::{Cancel, Job},
    color::ColorTheme,
    context::AppContext,
    event::Sender,
    git::{ChangedGitlinks, Commit, CommitHash, DiffWork, FileChange, PatchDirection, Repository},
    keybind::UserEvent,
    layout::{fit_size, Edge, Panel, RowMap, Target},
    pointer::OnPicks,
    search::{SearchOptions, SearchOutcome},
    widget::style::{
        focused_title, placeholder, render_scrollbar, title_notes, tree_panel_width,
        warned_panel_title,
    },
    widget::{
        diff::Step,
        diff_pane::DiffPane,
        file_text::{FileText, LineCursor},
        file_tree::{
            render_tree, replaced_note, Entry, FileTreeState, Folders, Root, TreeCursor,
            TreeSelection, TreeView,
        },
        submodule::SubmodulePanel,
        tree_query::SearchDirection,
    },
};

// The tabs of the commit detail section, switched with the panel numbers 3 to 5 (2 is the commit
// list).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DetailTab {
    #[default]
    Info,
    Changes,
    Files,
}

impl DetailTab {
    const ALL: [DetailTab; 3] = [DetailTab::Info, DetailTab::Changes, DetailTab::Files];

    // The tab after (or before) this one, around from the last to the first.
    pub fn cycle(self, toward: Toward) -> Self {
        let i = Self::ALL.iter().position(|t| *t == self);
        Self::ALL[toward.around(i, Self::ALL.len())]
    }

    pub fn from_number(n: usize) -> Option<Self> {
        Self::ALL.get(n.checked_sub(3)?).copied()
    }

    fn title(self) -> &'static str {
        match self {
            DetailTab::Info => "Info",
            DetailTab::Changes => "Changes",
            DetailTab::Files => "Files",
        }
    }
}

// Draws the tab titles over the top border of the detail section.
// `notes`, like the search and filter of the current tab, are shown after the titles, as a
// panel's.
// Returns where each tab title was drawn, for the clicks.
pub fn render_tab_titles(
    current: DetailTab,
    // false while the commit list has the focus
    focused: bool,
    warnings: &[&str],
    notes: Vec<String>,
    theme: &ColorTheme,
    area: Rect,
    buf: &mut Buffer,
) -> Vec<(DetailTab, Rect)> {
    let mut spans: Vec<Span> = DetailTab::ALL
        .iter()
        .enumerate()
        .map(|(i, tab)| {
            let title = format!(" [{}] {} ", i + 3, tab.title());
            if *tab == current && focused {
                focused_title(title, theme)
            } else if *tab == current {
                Span::raw(title).fg(theme.fg)
            } else {
                Span::raw(title).fg(theme.muted_fg)
            }
        })
        .collect();
    spans.extend(title_notes(warnings, notes, theme));
    let area = Rect::new(area.x + 1, area.y, area.width.saturating_sub(1), 1);
    let mut x = area.x;
    let titles = DetailTab::ALL.iter().zip(&spans).map(|(tab, span)| {
        let width = span.width() as u16;
        let title = Rect::new(x, area.y, width, 1).intersection(area);
        x = x.saturating_add(width);
        (*tab, title)
    });
    let titles = titles.collect();
    Line::from(spans).render(area, buf);
    titles
}

// Draws the title of a comparison of two commits over the top border of the detail section.
pub fn render_compare_title(
    title: &str,
    focused: bool,
    warnings: &[&str],
    notes: Vec<String>,
    theme: &ColorTheme,
    area: Rect,
    buf: &mut Buffer,
) {
    let spans = warned_panel_title(title, warnings, notes, focused, theme).spans;
    let area = Rect::new(area.x + 1, area.y, area.width.saturating_sub(1), 1);
    Line::from(spans).render(area, buf);
}

// A file changed by a commit, as listed in the changes tab.
#[derive(Debug)]
struct ChangedFile {
    path: String,
    // the source of a rename, which the diff needs too
    from: Option<String>,
    symbol: &'static str,
}

// The files a commit changed, as the changes tab lists them and in their tree, made on the thread
// loading them: a big commit takes a while. See `CommitChangesState::with_files`.
#[derive(Debug)]
pub struct CommitFiles {
    files: Vec<ChangedFile>,
    tree: FileTreeState,
    // the submodules among them, in the commit or its base
    gitlinks: ChangedGitlinks,
}

impl CommitFiles {
    // The files of `changes`, shown in `view`, on the first file rather than its directory; the
    // submodules among them are `gitlinks`.
    pub fn of(changes: &[FileChange], gitlinks: &ChangedGitlinks, view: TreeView) -> Self {
        let files: Vec<ChangedFile> = changes
            .iter()
            .map(|change| ChangedFile {
                path: change.path().to_string(),
                from: match change {
                    FileChange::Move { from, .. } => Some(from.clone()),
                    _ => None,
                },
                symbol: change.symbol(),
            })
            .collect();
        let mut tree = FileTreeState::new(
            FileTree::new(files.iter().map(|f| f.path.as_ref())),
            Folders::Open,
            Root::Shown,
            view,
        );
        if let Some(path) = tree
            .rows()
            .iter()
            .find(|r| !r.is_dir())
            .map(|r| r.path.clone())
        {
            tree.select_path(&path);
        }
        let gitlinks = gitlinks.clone();
        CommitFiles {
            files,
            tree,
            gitlinks,
        }
    }

    // None, while what a commit changed loads.
    pub fn none(view: TreeView) -> Self {
        CommitFiles::of(&[], &ChangedGitlinks::default(), view)
    }
}

#[derive(Debug)]
pub struct CommitChangesState<'a> {
    repository: &'a Repository,
    ctx: Rc<AppContext>,
    commit_hash: CommitHash,
    // compared to this commit instead of the parent
    base: Option<CommitHash>,
    files: Vec<ChangedFile>,
    // under the root row, expanded by default to show every changed file, like the local changes
    tree: FileTreeState,
    // the rows selected with v, which moving extends and esc clears
    picked: TreeSelection,
    // the diff of the selected file, loaded lazily, only while the tab is shown
    pub pane: DiffPane,
    // the selected submodule's commits, shown instead of its gitlink diff
    submodule: Option<SubmodulePanel<'a>>,
    // paths that are gitlinks in the commit or its base, so one-file views don't take one for a
    // file, and the submodule panel shows the commits between; loaded with the files, see
    // `Repository::changes_work`
    gitlinks: ChangedGitlinks,
}

impl<'a> CommitChangesState<'a> {
    // Replaced by another commit's: what it holds of its files is freed on another thread, as
    // 100k of them take the screen a while.
    pub fn free_elsewhere(self) {
        crate::background::drop_elsewhere((self.files, self.tree, self.picked));
    }

    #[cfg(test)]
    pub fn paths(&self) -> Vec<&str> {
        self.files.iter().map(|f| f.path.as_ref()).collect()
    }

    pub fn selected_row(&self) -> Option<&FileTreeRow> {
        self.tree.selected()
    }

    // The warning of the selected row of a file and a folder of one path, see `replaced_note`.
    pub fn replaced_note(&self) -> Option<String> {
        let RowKind::Replaced(file) = self.selected_row()?.kind else {
            return None;
        };
        Some(replaced_note(self.files[file].symbol))
    }

    // How the search for `query` went over the files, or the diff while it has the focus.
    pub fn search_outcome(&self, query: &str, options: SearchOptions) -> Option<SearchOutcome> {
        self.pane.search_outcome(query, options)
    }

    // Whether files are selected, while the visual selection or after it ended.
    pub fn has_tree_selection(&self) -> bool {
        !self.picked.is_empty()
    }

    pub fn picked_count(&self) -> usize {
        self.picked.len()
    }

    // Whether a picked row is `path` or a folder holding it, see `TreeSelection::contains_under`.
    pub fn picks_cover(&self, path: &str) -> bool {
        self.picked.contains_under(path)
    }

    pub fn picked_paths(&self) -> Vec<String> {
        self.picked.paths()
    }

    // The one file a single-file view works on: the selected file, or the one picked file. A
    // picked directory is not expanded, and a gitlink is not a file.
    pub fn single_picked_file(&self) -> Option<&str> {
        let path = if self.picked.is_empty() {
            match self.selected_row()?.entry()? {
                Entry::File(path) => path,
                Entry::Dir(_) | Entry::FileAndDir(_) => return None,
            }
        } else {
            // a file of the tree, looked up by path, see `FileTree::file_index`
            let path = self.picked.single_path()?;
            let file = &self.files[self.tree.file_index(path)?];
            (file.path == path).then_some(file.path.as_str())?
        };
        (!self.is_gitlink(path)).then_some(path)
    }

    fn is_gitlink(&self, path: &str) -> bool {
        self.gitlinks.contains(path)
    }

    // The entries to act on: the picked files and directories, or the selected row.
    pub fn picked_entries(&self) -> Vec<Entry<'_>> {
        self.picked.entries(&self.tree)
    }

    // Starts or ends a visual selection, selecting the files from where it started to the selected
    // one.
    pub fn toggle_visual(&mut self) {
        self.picked.toggle_visual(&mut self.tree);
    }

    pub fn cancel_tree_visual(&mut self) {
        self.picked.clear(&mut self.tree);
    }

    // The changes of the commit, loaded right away, shown in `view`.
    #[cfg(test)]
    pub fn new(
        repository: &'a Repository,
        ctx: Rc<AppContext>,
        commit_hash: CommitHash,
        view: TreeView,
    ) -> Self {
        let changes = repository.changes_work(None, &commit_hash)(&Cancel::default());
        let files = CommitFiles::of(&changes.changes, &changes.gitlinks, view);
        Self::with_files(repository, ctx, None, commit_hash, files)
    }

    // The changes from `base` to the commit, of its `files` as loaded, see `CommitFiles`.
    pub fn with_files(
        repository: &'a Repository,
        ctx: Rc<AppContext>,
        base: Option<CommitHash>,
        commit_hash: CommitHash,
        files: CommitFiles,
    ) -> Self {
        let CommitFiles {
            files,
            tree,
            gitlinks,
        } = files;
        Self {
            repository,
            ctx,
            commit_hash,
            base,
            files,
            tree,
            picked: TreeSelection::default(),
            pane: DiffPane::default(),
            submodule: None,
            gitlinks,
        }
    }

    // Shows the diff again, the same file around the changes as the settings say, loading on
    // another thread, the one before drawn meanwhile; selected again once loaded.
    pub fn reload_diff(&mut self, tx: &Sender) {
        let selection = self.pane.selection();
        self.pane.outdate();
        self.submodule = None;
        self.ensure_loaded_in_background(tx);
        self.pane.restore(selection);
    }

    // Loads the diff of the selected row, or waits for the one loading in the background: before a
    // key acts on it.
    pub fn ensure_loaded(&mut self) {
        if let Some(submodule) = &mut self.submodule {
            submodule.wait(&self.ctx);
        }
        if self.pane.loading_since().is_some() {
            self.pane.wait_loading();
            return;
        }
        if let Some(work) = self.diff_work(None) {
            self.pane
                .show_loaded(&work(&Cancel::default()), self.repository);
        }
    }

    // When its diff or submodule started loading in the background, None when neither does.
    pub fn loading_since(&self) -> Option<Instant> {
        let submodule = self
            .submodule
            .as_ref()
            .and_then(SubmodulePanel::loading_since);
        self.pane.loading_since().into_iter().chain(submodule).min()
    }

    // Before drawing: starts loading the diff of the selected row on another thread, the screen
    // keeping up with the keys meanwhile, or shows it once loaded.
    pub fn ensure_loaded_in_background(&mut self, tx: &Sender) {
        if let Some(submodule) = &mut self.submodule {
            submodule.poll(&self.ctx);
        }
        if self.pane.poll_loading() || self.pane.loading_since().is_some() {
            return;
        }
        if let Some(work) = self.diff_work(Some(tx)) {
            self.pane
                .load_in_background(tx.clone(), self.repository.converted_paths(), work);
        }
    }

    // The work loading the diff of the selected row, None when it is loaded or a submodule shows
    // its commits instead, loading them with `tx` on another thread, see `SubmodulePanel::between`.
    fn diff_work(&mut self, tx: Option<&Sender>) -> Option<DiffWork> {
        if self.pane.diff().is_some() || self.submodule.is_some() {
            return None;
        }
        // a submodule shows its own commits instead of the gitlink diff
        if let Some(submodule) = self.load_submodule(tx) {
            self.submodule = Some(submodule);
            self.pane.set_diff(None);
            return None;
        }
        let work = match self.tree.selected() {
            Some(row) => {
                // a directory shows the diff of all its changed files, those passing the filter
                let files: Vec<&ChangedFile> = self
                    .files
                    .iter()
                    .filter(|f| row.contains(&f.path))
                    .filter(|f| self.tree.keeps(&f.path))
                    .collect();
                let mut paths: Vec<&str> = match self.tree.filter() {
                    Some(_) if row.is_dir() => files.iter().map(|f| f.path.as_ref()).collect(),
                    _ => vec![row.path.as_ref()],
                };
                paths.extend(files.iter().filter_map(|f| f.from.as_deref()));
                let context = self.ctx.diff_context.get();
                match &self.base {
                    Some(base) => self.repository.diff_between_work(
                        base.as_str(),
                        self.commit_hash.as_str(),
                        &paths,
                        context,
                    ),
                    None => self
                        .repository
                        .commit_diff_work(&self.commit_hash, &paths, context),
                }
            }
            None => Box::new(|_: &Cancel| String::new()),
        };
        Some(work)
    }

    // The submodule of the selected file, between the gitlink of the base (or the parent) and the
    // commit's, when both have one. None for a directory or a plain file.
    fn load_submodule(&self, tx: Option<&Sender>) -> Option<SubmodulePanel<'a>> {
        let row = self.tree.selected()?;
        if row.is_dir() {
            return None;
        }
        let path: &str = &row.path;
        // a plain file runs no git to tell
        if !self.is_gitlink(path) {
            return None;
        }
        let to = self.gitlinks.commit.get(path)?;
        let from = self.gitlinks.base.get(path)?;
        Some(SubmodulePanel::between(
            self.repository,
            &self.ctx,
            path,
            from,
            Some(to),
            None,
            tx,
        ))
    }

    // Whether the files are being selected from where the visual selection started.
    pub fn is_tree_visual(&self) -> bool {
        self.tree.is_visual()
    }

    // Clears the files and the lines picked but in the panel of `target`, see `App::clear_picks_off`.
    pub fn clear_picks_off(&mut self, target: Option<Target>) {
        if target != Some(Target::DetailFiles) {
            self.picked.clear(&mut self.tree);
        }
        if target != Some(Target::DetailPane) {
            self.pane.clear_picks();
        }
    }

    // Selects the file at `row` the mouse points at, out of the diff, see `OnPicks`.
    pub fn point(&mut self, row: Option<usize>, picks: OnPicks) {
        self.pane.leave();
        self.picked.prepare_point(&mut self.tree, row, picks);
        if let Some(row) = row {
            self.update_tree(|tree| tree.select_index(row));
        }
    }

    // How the files are shown, kept for the next commit.
    pub fn tree_view(&self) -> TreeView {
        self.tree.view()
    }

    // The filter the files are shown with.
    pub fn filter(&self) -> Option<&str> {
        self.tree.filter()
    }

    // Applies a tree operation; the diff of another row selected loads once used, see
    // `ensure_loaded`.
    pub fn update_tree<R>(&mut self, f: impl FnOnce(&mut FileTreeState) -> R) -> R {
        let before = self.tree.selected().map(|r| r.path.clone());
        let result = f(&mut self.tree);
        self.picked.sync_visual(&self.tree);
        if self.tree.selected().map(|r| &r.path) != before.as_ref() {
            self.pane.outdate();
            self.submodule = None;
        }
        result
    }

    // Whether hunks were left out of the diff of the selected file, see
    // `ParsedDiff::drop_converted`; a directory opens and closes instead.
    pub fn is_converted(&self) -> bool {
        self.tree.selected().is_some_and(|r| !r.is_dir())
            && self.pane.diff().is_some_and(|d| d.converted)
    }

    // The submodule panel's graph images, drawn beside the file tree, see `CommitListState`.
    pub fn prepare_submodule_uploads(&mut self) {
        if let Some(submodule) = &mut self.submodule {
            submodule.ensure_visible_graph_uploaded();
        }
    }

    pub fn drain_submodule_uploads(&mut self) -> Vec<String> {
        self.submodule
            .as_mut()
            .map_or_else(Vec::new, SubmodulePanel::drain_pending_graph_uploads)
    }

    // The height the submodule's commits are drawn in, set before their graph images are prepared.
    pub fn set_submodule_height(&mut self, height: usize) {
        if let Some(submodule) = &mut self.submodule {
            submodule.set_list_height(height);
        }
    }
}

// The contents of the file selected in the files tab.
#[derive(Debug)]
enum FilePreview {
    // the lines of a file, in `CommitFilesState::text`: its cursor shown while the selection moves
    // in them, else the files keep the focus
    Text(LineCursor),
    Binary,
    Directory,
    // a gitlink, whose commits are shown on the Changes tab
    Submodule,
    Error(String),
    // the file's contents loading on another thread, see `ensure_loaded_in_background`
    Loading(Job<FileContent>),
}

// A file's contents as the preview shows them, made on the thread loading them: a big file takes a
// while to convert.
#[derive(Debug)]
enum FileContent {
    // as in the file, to copy; tabs are expanded when shown
    Lines(Vec<String>),
    Binary,
    Error(String),
}

impl FileContent {
    fn of(bytes: Result<Vec<u8>, String>) -> Self {
        match bytes {
            Ok(bytes) if crate::git::is_binary(&bytes) => FileContent::Binary,
            Ok(bytes) => {
                let text = crate::git::text_from_git(&bytes);
                FileContent::Lines(text.lines().map(String::from).collect())
            }
            Err(err) => FileContent::Error(err),
        }
    }
}

#[derive(Debug)]
pub struct CommitFilesState<'a> {
    repository: &'a Repository,
    commit_hash: CommitHash,
    // the first parent of the commit and the changes from it, to work out the files of the
    // commits next to it without listing them all again
    first_parent: Option<CommitHash>,
    changes: Arc<[FileChange]>,
    // the files of the commit once listed, or worked out
    paths: Option<BTreeSet<String>>,
    // the gitlinks of the commit, which are not files to preview or act on: listed with its
    // paths, else stepped along with them, see `set_commit`
    gitlinks: FxHashSet<String>,
    gitlinks_for: Option<CommitHash>,
    // the gitlinks among the paths the commit changed, to step to its parent with, see
    // `Repository::changes_work`
    changed_gitlinks: ChangedGitlinks,
    // the files of the commit and their tree being built on another thread, see
    // `ensure_loaded_in_background`; the paths worked out are moved there meanwhile
    tree_loading: Option<Job<ListedFiles>>,
    // loaded lazily, only once the tab is shown
    tree: FilesTree,
    // the rows selected with v, which moving extends and esc clears
    picked: TreeSelection,
    preview: Option<FilePreview>,
    // the preview shown before the one loading, drawn meanwhile with the lines still in `text`;
    // no key acts on it
    shown_before: Option<FilePreview>,
    // the lines of a file with text, see `FilePreview::Text`
    text: FileText,
    // the preview entered while it or the files load, entered once loaded, see `enter`
    enter_loaded: bool,
}

// The files of a commit and their tree, built on another thread, as 100k files take a while:
// listed by git with its gitlinks, or worked out from the commit next to it, see `set_commit`,
// whose gitlinks were worked out with them.
#[derive(Debug)]
struct ListedFiles {
    paths: BTreeSet<String>,
    // None when worked out
    gitlinks: Option<FxHashSet<String>>,
    tree: FileTree,
}

impl ListedFiles {
    fn listed((paths, gitlinks): crate::git::CommitTree) -> Self {
        Self::of(paths.into_iter().collect(), Some(gitlinks))
    }

    fn of(paths: BTreeSet<String>, gitlinks: Option<FxHashSet<String>>) -> Self {
        let tree = FileTree::new(paths.iter().map(String::as_str));
        ListedFiles {
            paths,
            gitlinks,
            tree,
        }
    }
}

// The tree of the files of the commit once loaded, else the one they are to be shown like: of the
// commit shown before, or with no files at first, whose expanded directories, selection and view
// are kept.
#[derive(Debug)]
enum FilesTree {
    Loaded(FileTreeState),
    Waiting(FileTreeState),
}

impl FilesTree {
    fn loaded(&self) -> Option<&FileTreeState> {
        match self {
            FilesTree::Loaded(tree) => Some(tree),
            FilesTree::Waiting(_) => None,
        }
    }

    fn loaded_mut(&mut self) -> Option<&mut FileTreeState> {
        match self {
            FilesTree::Loaded(tree) => Some(tree),
            FilesTree::Waiting(_) => None,
        }
    }

    // Keeps the files loaded to show the next ones like them.
    fn unload(&mut self) {
        if let FilesTree::Loaded(tree) = self {
            // moved rather than copied, a tree can have 100k files; one with none meanwhile
            let none = FileTreeState::new(
                FileTree::default(),
                Folders::Closed,
                Root::Hidden,
                TreeView::Tree,
            );
            *self = FilesTree::Waiting(std::mem::replace(tree, none));
        }
    }
}

impl<'a> CommitFilesState<'a> {
    // As a tree or a list, that of the tree before while this one loads.
    pub fn tree_view(&self) -> TreeView {
        match &self.tree {
            FilesTree::Loaded(tree) | FilesTree::Waiting(tree) => tree.view(),
        }
    }

    pub fn selected_row(&self) -> Option<&FileTreeRow> {
        self.tree.loaded()?.selected()
    }

    pub fn preview_selected_row(&self) -> usize {
        self.text.selected_line()
    }

    // How the search for `query` went over the preview; the files are only filtered.
    pub fn search_outcome(&self, query: &str, options: SearchOptions) -> SearchOutcome {
        self.text.search_outcome(query, options)
    }

    // Whether the files are being selected from where the visual selection started.
    pub fn is_tree_visual(&self) -> bool {
        self.tree.loaded().is_some_and(FileTreeState::is_visual)
    }

    // Whether files are selected, while the visual selection or after it ended.
    pub fn has_tree_selection(&self) -> bool {
        !self.picked.is_empty()
    }

    pub fn picked_count(&self) -> usize {
        self.picked.len()
    }

    pub fn picked_paths(&self) -> Vec<String> {
        self.picked.paths()
    }

    // The one file a single-file view works on: the selected file, or the one picked file. A
    // picked directory is not expanded, and a gitlink is not a file.
    pub fn single_picked_file(&self) -> Option<&str> {
        let path = if self.picked.is_empty() {
            match self.selected_row()?.entry()? {
                Entry::File(path) => path,
                Entry::Dir(_) | Entry::FileAndDir(_) => return None,
            }
        } else {
            let path = self.picked.single_path()?;
            self.paths.as_ref()?.contains(path).then_some(path)?
        };
        (!self.is_gitlink(path)).then_some(path)
    }

    fn is_gitlink(&self, path: &str) -> bool {
        self.gitlinks_for.as_ref() == Some(&self.commit_hash) && self.gitlinks.contains(path)
    }

    // The entries to act on: the picked files and directories, or the selected row.
    pub fn picked_entries(&self) -> Vec<Entry<'_>> {
        self.tree
            .loaded()
            .map_or_else(Vec::new, |tree| self.picked.entries(tree))
    }

    // Clears the files and the lines picked but in the panel of `target`, see `App::clear_picks_off`.
    pub fn clear_picks_off(&mut self, target: Option<Target>) {
        if target != Some(Target::DetailFiles) {
            match self.tree.loaded_mut() {
                Some(tree) => self.picked.clear(tree),
                None => self.picked.clear_picks(),
            }
        }
        if target != Some(Target::DetailPane) {
            self.text.cancel_visual();
        }
    }

    // Selects the file at `row` the mouse points at, back from the preview, see `OnPicks`.
    pub fn point(&mut self, row: Option<usize>, picks: OnPicks) {
        self.back();
        let Self { tree, picked, .. } = self;
        if let Some(tree) = tree.loaded_mut() {
            picked.prepare_point(tree, row, picks);
        }
        if let Some(row) = row {
            self.update_tree(|tree| tree.select_index(row));
        }
    }

    // Selects the line at `row` of the preview the mouse points at, going into it; on empty space
    // only going into it.
    pub fn point_preview(&mut self, row: Option<usize>, picks: OnPicks) {
        if self.enter() {
            self.text.prepare_point(row, picks);
            if let Some(row) = row {
                self.text.select_line(row);
            }
        }
    }

    // Starts or ends a visual selection, selecting the files from where it started to the selected
    // one.
    pub fn toggle_tree_visual(&mut self) {
        let Self { tree, picked, .. } = self;
        if let Some(tree) = tree.loaded_mut() {
            picked.toggle_visual(tree);
        }
    }

    pub fn cancel_tree_visual(&mut self) {
        let Self { tree, picked, .. } = self;
        match tree.loaded_mut() {
            Some(tree) => picked.clear(tree),
            None => picked.clear_picks(),
        }
    }

    // `view` is how the files show, as a tree or a list. The changes of the commit come with its
    // gitlinks once loaded, see `set_commit`.
    pub fn new(repository: &'a Repository, commit: &Commit, view: TreeView) -> Self {
        Self {
            repository,
            commit_hash: commit.commit_hash.clone(),
            first_parent: commit.parent_commit_hashes.first().cloned(),
            changes: Arc::default(),
            paths: None,
            gitlinks: FxHashSet::default(),
            gitlinks_for: None,
            changed_gitlinks: ChangedGitlinks::default(),
            tree_loading: None,
            // collapsed by default, a whole repository is too much to show at once
            tree: FilesTree::Waiting(FileTreeState::new(
                FileTree::default(),
                Folders::Closed,
                Root::Hidden,
                view,
            )),
            picked: TreeSelection::default(),
            preview: None,
            shown_before: None,
            enter_loaded: false,
            text: FileText::default(),
        }
    }

    // Shows another commit's files, keeping the expanded directories and the selected path.
    // Stepping to the parent or a child of the commit works out its files from the changes
    // between them, keeping the tree when no file was added, deleted or moved.
    // `gitlinks` are those among its changes.
    pub fn set_commit(
        &mut self,
        commit: &Commit,
        changes: &Arc<[FileChange]>,
        gitlinks: &ChangedGitlinks,
    ) {
        self.enter_loaded = false;
        let hash = &commit.commit_hash;
        let first_parent = commit.parent_commit_hashes.first();
        let step = if first_parent == Some(&self.commit_hash) {
            Some((&changes[..], PatchDirection::Forward))
        } else if self.first_parent.as_ref() == Some(hash) {
            Some((&self.changes[..], PatchDirection::Reverse))
        } else {
            None
        };
        let known = self.gitlinks_for.as_ref() == Some(&self.commit_hash);
        let same_paths = match (self.paths.take(), step) {
            (Some(mut paths), Some((changes, direction))) if known => {
                let changed = apply_changes(&mut paths, changes, direction);
                self.paths = Some(paths);
                // only the changed paths can have become or stopped being gitlinks: those of the
                // commit stepped to among them were found with its changes, or, stepping back to
                // the parent, with those of the commit stepped from; with none before, none goes
                if !self.gitlinks.is_empty() {
                    let touched: FxHashSet<&str> = changes
                        .iter()
                        .flat_map(|change| {
                            let from = match change {
                                FileChange::Move { from, .. } => Some(from.as_str()),
                                _ => None,
                            };
                            std::iter::once(change.path()).chain(from)
                        })
                        .collect();
                    self.gitlinks
                        .retain(|path| !touched.contains(path.as_str()));
                }
                let stepped = match direction {
                    PatchDirection::Forward => &gitlinks.commit,
                    PatchDirection::Reverse => &self.changed_gitlinks.base,
                };
                self.gitlinks.extend(stepped.keys().cloned());
                self.gitlinks_for = Some(hash.clone());
                !changed
            }
            _ => false,
        };
        self.changed_gitlinks = gitlinks.clone();

        self.commit_hash = hash.clone();
        self.first_parent = first_parent.cloned();
        self.changes = Arc::clone(changes);
        // the files of the commit before, loaded late
        self.tree_loading = None;
        if let Some(tree) = self.tree.loaded_mut() {
            tree.cancel_visual();
        }
        self.picked.clear_picks();
        if !same_paths {
            self.tree.unload();
        }
        self.replace_preview();
    }

    // Loads the files and the preview of the selected one, or waits for those loading in the
    // background: before a key acts on them.
    pub fn ensure_loaded(&mut self) {
        self.ensure_tree();
        match self.preview.take() {
            Some(FilePreview::Loading(job)) => self.show_content(job.wait()),
            None => {
                if let Some(work) = self.preview_work() {
                    self.show_content(work(&Cancel::default()));
                }
            }
            preview => self.preview = preview,
        }
    }

    // Loads the files, or waits for them loading in the background: before a key acts on them.
    pub fn ensure_tree(&mut self) {
        let listed = match self.tree_loading.take() {
            Some(job) => job.wait(),
            None if self.tree.loaded().is_some() => return,
            None => self.listed_work()(&Cancel::default()),
        };
        self.show_listed(listed);
    }

    // What lists the files of the commit and builds their tree: from the paths worked out when
    // there are, else listed by git.
    fn listed_work(&mut self) -> Box<dyn FnOnce(&Cancel) -> ListedFiles + Send> {
        match self.paths.take() {
            Some(paths) => Box::new(move |_| ListedFiles::of(paths, None)),
            None => {
                let list = self.repository.commit_tree_work(&self.commit_hash);
                Box::new(move |cancel| ListedFiles::listed(list(cancel)))
            }
        }
    }

    // Shows the files listed, keeping the directories expanded before.
    fn show_listed(&mut self, listed: ListedFiles) {
        self.paths = Some(listed.paths);
        if let Some(gitlinks) = listed.gitlinks {
            self.gitlinks = gitlinks;
            self.gitlinks_for = Some(self.commit_hash.clone());
        }
        if let FilesTree::Waiting(before) = &self.tree {
            self.tree = FilesTree::Loaded(before.with_tree(listed.tree));
            self.replace_preview();
        }
    }

    // Whether the files are shown in their tree, rather than loading in the background or left
    // to load.
    pub fn is_tree_loaded(&self) -> bool {
        self.tree.loaded().is_some()
    }

    // Before drawing: starts loading the files, then the preview of the selected one, on another
    // thread, the screen keeping up with the keys meanwhile, or shows them once loaded.
    pub fn ensure_loaded_in_background(&mut self, tx: &Sender) {
        self.text.measure_in_background(tx);
        if self.tree.loaded().is_none() {
            if self.tree_loading.is_none() {
                let work = self.listed_work();
                // stopped once replaced or dropped, see `Job::read`
                self.tree_loading = Some(Job::read(tx.clone(), work));
            }
            let Some(listed) = self.tree_loading.as_ref().and_then(Job::try_take) else {
                return;
            };
            self.tree_loading = None;
            self.show_listed(listed);
        }
        match self.preview.take() {
            Some(FilePreview::Loading(job)) => match job.try_take() {
                Some(content) => self.show_content(content),
                None => self.preview = Some(FilePreview::Loading(job)),
            },
            None => {
                if let Some(work) = self.preview_work() {
                    // stopped once moved past, see `Job::read`
                    let job = Job::read(tx.clone(), work);
                    self.preview = Some(FilePreview::Loading(job));
                }
            }
            preview => self.preview = preview,
        }
    }

    // When its tree or file preview started loading in the background, None when neither does.
    pub fn loading_since(&self) -> Option<Instant> {
        let preview = match &self.preview {
            Some(FilePreview::Loading(job)) => Some(job.started()),
            _ => None,
        };
        self.tree_loading
            .as_ref()
            .map(Job::started)
            .into_iter()
            .chain(preview)
            .min()
    }

    // Another row or commit: its preview loads once used, see `ensure_loaded`; the one shown
    // stays drawn meanwhile.
    fn replace_preview(&mut self) {
        match self.preview.take() {
            None | Some(FilePreview::Loading(_)) => {}
            shown => self.shown_before = shown,
        }
    }

    // Filters the files, those still loading too: the tree loaded keeps the filter of the one
    // waiting, see `show_listed`.
    pub fn set_filter(&mut self, filter: Option<&str>, options: SearchOptions) {
        if let FilesTree::Waiting(tree) = &mut self.tree {
            tree.set_filter(filter, options);
        }
        self.update_tree(|t| t.set_filter(filter, options));
    }

    // Applies a tree operation; None before the tree is loaded.
    pub fn update_tree<R>(&mut self, f: impl FnOnce(&mut FileTreeState) -> R) -> Option<R> {
        let (result, selected_changed) = {
            let tree = self.tree.loaded_mut()?;
            let before = tree.selected().map(|r| r.path.clone());
            let result = f(tree);
            let changed = tree.selected().map(|r| &r.path) != before.as_ref();
            (result, changed)
        };
        if let Some(tree) = self.tree.loaded() {
            self.picked.sync_visual(tree);
        }
        if selected_changed {
            self.enter_loaded = false;
            self.replace_preview();
        }
        Some(result)
    }

    // Scrolls the preview by the scroll keys, or moves the selected line half a page; returns
    // whether `event` was one.
    pub fn scroll_preview(&mut self, event: UserEvent) -> bool {
        self.is_preview_focused() && self.text.scroll(event)
    }

    // The filter the files are shown with, kept by the tree before while they load.
    pub fn filter(&self) -> Option<&str> {
        match &self.tree {
            FilesTree::Loaded(tree) | FilesTree::Waiting(tree) => tree.filter(),
        }
    }

    // Entered once loaded too, see `enter`: the keys of the preview wait for it.
    pub fn is_preview_focused(&self) -> bool {
        self.enter_loaded || matches!(self.preview, Some(FilePreview::Text(LineCursor::Shown)))
    }

    // Whether the lines of the preview are being selected from where the visual selection started.
    pub fn is_visual(&self) -> bool {
        self.text.is_visual()
    }

    // Whether lines of the preview are selected, while the visual selection or after it ended.
    pub fn has_selection(&self) -> bool {
        self.text.has_selection()
    }

    // Starts or ends a visual selection of the preview's lines, while the preview has the focus.
    pub fn toggle_visual(&mut self) {
        if self.is_preview_focused() {
            self.text.toggle_visual();
        }
    }

    pub fn cancel_visual(&mut self) {
        self.text.cancel_visual();
    }

    // Whether the preview can have the focus, which only a file with text can.
    fn has_text(&self) -> bool {
        matches!(self.preview, Some(FilePreview::Text(_))) && !self.text.lines().is_empty()
    }

    // Moves the focus into the preview of a file, on the first line shown; while it or the files
    // load, once it is loaded, see `show_content`. False when it has no text.
    pub fn enter(&mut self) -> bool {
        if !self.has_text() {
            self.enter_loaded = self.loading_since().is_some();
            return self.enter_loaded;
        }
        self.enter_loaded = false;
        if !self.is_preview_focused() {
            self.preview = Some(FilePreview::Text(LineCursor::Shown));
            self.text.select_shown();
        }
        true
    }

    // Moves the focus back to the files; false when it is there.
    pub fn back(&mut self) -> bool {
        let focused = self.is_preview_focused();
        self.enter_loaded = false;
        if focused && self.has_text() {
            self.preview = Some(FilePreview::Text(LineCursor::Hidden));
        }
        focused
    }

    pub fn step(&mut self, step: Step) {
        if self.has_text() {
            self.text.step(step);
        }
    }

    // See `FileText::selected_name`.
    pub fn selected_name(&self) -> &'static str {
        self.text.selected_name()
    }

    // The selected line of the preview, to copy.
    pub fn selected_text(&self) -> Option<String> {
        self.text
            .selected_text()
            .filter(|_| self.is_preview_focused())
    }

    // The lines of the preview its link points at, from 1, see `FileText::selected_lines`.
    pub fn selected_lines(&self) -> Option<RangeInclusive<usize>> {
        let lines = self.text.selected_lines();
        self.selected_text()
            .map(|_| lines.start() + 1..=lines.end() + 1)
    }

    // Selects the line of the preview matching `query` from the line `from`; false when nothing
    // matches.
    pub fn search_preview(
        &mut self,
        query: &str,
        from: usize,
        direction: SearchDirection,
        options: SearchOptions,
    ) -> bool {
        if !self.has_text() || !self.text.search(query, from, direction, options) {
            return false;
        }
        self.preview = Some(FilePreview::Text(LineCursor::Shown));
        true
    }

    // The preview of the selected row, a directory and a submodule right away, else the work
    // loading the file's contents.
    fn preview_work(&mut self) -> Option<impl FnOnce(&Cancel) -> FileContent + Send + 'static> {
        // a directory or a submodule has no text to enter, see `enter`
        let entered = std::mem::take(&mut self.enter_loaded);
        let Some(row) = self.tree.loaded().and_then(|t| t.selected()) else {
            self.preview = Some(FilePreview::Directory);
            return None;
        };
        if row.is_dir() {
            self.preview = Some(FilePreview::Directory);
            return None;
        }
        if self.is_gitlink(&row.path) {
            self.preview = Some(FilePreview::Submodule);
            return None;
        }
        let work = self
            .repository
            .commit_file_content_work(&self.commit_hash, &row.path);
        self.enter_loaded = entered;
        Some(move |cancel: &Cancel| FileContent::of(work(cancel)))
    }

    fn show_content(&mut self, content: FileContent) {
        let preview = match content {
            FileContent::Lines(lines) => {
                self.text.set_lines(lines);
                FilePreview::Text(LineCursor::Hidden)
            }
            FileContent::Binary => FilePreview::Binary,
            FileContent::Error(err) => FilePreview::Error(err),
        };
        self.preview = Some(preview);
        // entered while loading, see `enter`; a file without text isn't
        if std::mem::take(&mut self.enter_loaded) {
            self.enter();
        }
    }
}

// Applies the changes of a commit to the files of its parent (forward), or takes them back from
// the files of the commit (in reverse); returns whether a file was added, deleted or moved.
fn apply_changes(
    paths: &mut BTreeSet<String>,
    changes: &[FileChange],
    direction: PatchDirection,
) -> bool {
    let mut changed = false;
    for change in changes {
        let (added, removed) = match change {
            FileChange::Modify { .. } => continue,
            FileChange::Add { path } => (Some(path), None),
            FileChange::Delete { path } => (None, Some(path)),
            FileChange::Move { from, to } => (Some(to), Some(from)),
        };
        let (added, removed) = match direction {
            PatchDirection::Forward => (added, removed),
            PatchDirection::Reverse => (removed, added),
        };
        if let Some(path) = removed {
            paths.remove(path);
        }
        if let Some(path) = added {
            paths.insert(path.clone());
        }
        changed = true;
    }
    changed
}

// The changes or the files tab of the details: a file tree beside the diff or the preview.
pub struct CommitTab {
    ctx: Rc<AppContext>,
    // highlighted in the diff or the preview
    pane_search: Option<String>,
    // the panel has the focus, its border the accent's color
    focused: bool,
}

impl CommitTab {
    pub fn new(ctx: Rc<AppContext>, pane_search: Option<&str>, focused: bool) -> Self {
        Self {
            ctx,
            pane_search: pane_search.map(String::from),
            focused,
        }
    }

    pub fn render_changes(self, area: Rect, buf: &mut Buffer, state: &mut CommitChangesState) {
        let theme = &self.ctx.color_theme;
        let [tree_area, diff_area] = split_tree_and_side(&self.ctx, area, buf);

        let empty = if state.files.is_empty() {
            "No changes"
        } else {
            "No matches"
        };
        // the panel's focus on the tree, not on the diff beside it
        let tree_focused = self.focused && !state.pane.is_focused();
        let cursor = if tree_focused {
            TreeCursor::Bright
        } else {
            TreeCursor::Dim
        };
        let offset = render_tree(
            buf,
            tree_area,
            Target::DetailFiles,
            &state.tree,
            |i| Some(state.files[i].symbol),
            |path| state.picked.contains(path),
            cursor,
            empty,
            None,
            &self.ctx,
        );
        let thumb = render_tree_scrollbar(buf, tree_area, &state.tree, offset, tree_focused, theme);
        self.ctx
            .layout
            .borrow_mut()
            .record_thumb(Target::DetailFiles, thumb);

        let scrollbar = Rect::new(diff_area.right(), diff_area.y, 1, diff_area.height);
        // a submodule shows its own commits, with the graph, instead of the gitlink diff
        if let Some(submodule) = state.submodule.as_mut() {
            submodule.render_bare(&self.ctx, diff_area, scrollbar, buf, self.focused);
            return;
        }

        let search = self.pane_search.as_deref();
        // lit with the focus on it, not on the tree beside it, like every panel
        let pane_focused = self.focused && state.pane.is_focused();
        state.pane.render(
            diff_area,
            Target::DetailPane,
            scrollbar,
            buf,
            &self.ctx,
            pane_focused,
            search,
        );
    }

    pub fn render_files(self, area: Rect, buf: &mut Buffer, state: &mut CommitFilesState) {
        let theme = &self.ctx.color_theme;
        let [tree_area, preview_area] = split_tree_and_side(&self.ctx, area, buf);

        if let Some(tree) = state.tree.loaded() {
            let focused = self.focused && !state.is_preview_focused();
            // an empty root commit has none, else the filter hides them
            let empty = match tree.filter() {
                Some(_) => "No matches",
                None => "No files",
            };
            let cursor = if focused {
                TreeCursor::Bright
            } else {
                TreeCursor::Dim
            };
            let offset = render_tree(
                buf,
                tree_area,
                Target::DetailFiles,
                tree,
                |_| None,
                |path| state.picked.contains(path),
                cursor,
                empty,
                None,
                &self.ctx,
            );
            let thumb = render_tree_scrollbar(buf, tree_area, tree, offset, focused, theme);
            self.ctx
                .layout
                .borrow_mut()
                .record_thumb(Target::DetailFiles, thumb);
        }

        let dim = |text: String| vec![placeholder(text, theme)];
        // while the next preview loads, the one before without its cursor
        let loading = matches!(state.preview, Some(FilePreview::Loading(_)));
        let preview = match loading {
            true => &state.shown_before,
            false => &state.preview,
        };
        let lines = match preview {
            Some(FilePreview::Text(cursor)) => {
                let search = self.pane_search.as_deref();
                let ctx = &self.ctx;
                let cursor = if loading { LineCursor::Hidden } else { *cursor };
                state.text.render(
                    preview_area,
                    Target::DetailPane,
                    buf,
                    ctx,
                    self.focused && state.is_preview_focused(),
                    cursor,
                    search,
                );
                return;
            }
            Some(FilePreview::Binary) => dim("Binary file".into()),
            Some(FilePreview::Submodule) => {
                dim("Submodule, its commits are on the Changes tab".into())
            }
            Some(FilePreview::Error(err)) => dim(err.clone()),
            Some(FilePreview::Directory | FilePreview::Loading(_)) | None => Vec::new(),
        };
        Paragraph::new(lines).render(preview_area, buf);
    }
}

// Where the tree and the side beside it are drawn, before either has the room of its border.
struct TreeSideAreas {
    tree: Rect,
    tree_inner: Rect,
    side: Rect,
}

fn tree_and_side_areas(ctx: &AppContext, inner: Rect) -> TreeSideAreas {
    let default = tree_panel_width(inner.width);
    let tree_width = ctx.layout.borrow().size(Panel::DetailTree, default);
    // both keep some room
    let tree_width = fit_size(tree_width, inner.width, 10, 10);
    let [tree_area, side_area] =
        Layout::horizontal([Constraint::Length(tree_width), Constraint::Min(0)]).areas(inner);
    let tree_inner = Block::default()
        .borders(Borders::RIGHT)
        .padding(Padding::horizontal(1))
        .inner(tree_area);
    let side = Rect {
        x: side_area.x + 1,
        width: side_area.width.saturating_sub(1),
        ..side_area
    };
    TreeSideAreas {
        tree: tree_area,
        tree_inner,
        side,
    }
}

// The area beside the tree, for the page to size the submodule panel before its graph images are
// prepared.
pub fn changes_side_area(ctx: &AppContext, inner: Rect) -> Rect {
    tree_and_side_areas(ctx, inner).side
}

// Draws the divider, returning the tree area and the area beside it.
fn split_tree_and_side(ctx: &AppContext, inner: Rect, buf: &mut Buffer) -> [Rect; 2] {
    let theme = &ctx.color_theme;
    let areas = tree_and_side_areas(ctx, inner);
    ctx.layout
        .borrow_mut()
        .place(Panel::DetailTree, areas.tree, Edge::Right);
    let tree_block = Block::default()
        .borders(Borders::RIGHT)
        .style(Style::default().fg(theme.divider_fg))
        .padding(Padding::horizontal(1));
    tree_block.render(areas.tree, buf);
    [areas.tree_inner, areas.side]
}

// The scrollbar of a tree beside a diff or a preview, on the divider past its padding.
fn render_tree_scrollbar(
    buf: &mut Buffer,
    area: Rect,
    tree: &FileTreeState,
    offset: usize,
    focused: bool,
    theme: &ColorTheme,
) -> Option<(Rect, RowMap)> {
    let divider = Rect::new(area.right() + 1, area.y, 1, area.height);
    // the accent's while the tree has the focus, like the other panels' scrollbars
    render_scrollbar(buf, divider, tree.rows().len(), offset, focused, theme)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        git::SortCommit,
        path_tree::ROOT_PATH,
        test_support::git::{git, GitRepository},
        test_support::ui::test_ctx,
    };

    // An empty root commit has no files to list: it said "No matches" with nothing filtered.
    #[test]
    fn test_files_of_an_empty_root_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        git.commit("empty", "2024-01-01");
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let commit = repository.all_commits()[0].clone();
        let mut files = CommitFilesState::new(&repository, &commit, TreeView::Tree);
        files.ensure_loaded();
        let area = Rect::new(0, 0, 60, 5);
        let mut buf = Buffer::empty(area);
        CommitTab::new(test_ctx(), None, true).render_files(area, &mut buf, &mut files);
        let drawn = crate::test_support::ui::dump(&buf);
        assert!(drawn.contains("No files"), "{drawn}");
    }

    // The trees of the changes and files tabs kept their bar bright with the focus elsewhere,
    // unlike every list; and the diff or preview beside them their scrollbar, with the tree
    // focused, unlike the local changes' and the timeline's.
    #[test]
    fn test_tree_bars_dim_without_the_focus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        let long: String = (0..40).map(|i| format!("{i}\n")).collect();
        fs::write(path.join("a.txt"), long).unwrap();
        git.add(&["a.txt"]);
        git.commit("first", "2024-01-01");
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let commit = repository.all_commits()[0].clone();
        let theme = test_ctx().color_theme.clone();
        let bar = |buf: &Buffer| {
            let area = buf.area;
            (0..area.height)
                .flat_map(|y| (0..area.width).map(move |x| (x, y)))
                .find(|&xy| buf[xy].symbol() == "▌")
                .map(|xy| buf[xy].fg)
        };
        // the scrollbar of the diff or preview, in the right half, on the border right of `area`
        // as the details draw it
        let thumb = |buf: &Buffer| {
            let area = buf.area;
            (0..area.height)
                .flat_map(|y| (area.width / 2..area.width).map(move |x| (x, y)))
                .find(|&xy| buf[xy].symbol() == "█")
                .map(|xy| buf[xy].fg)
        };
        for focused in [true, false] {
            let expected = Some(match focused {
                true => theme.highlight_fg,
                false => theme.muted_fg,
            });
            let area = Rect::new(0, 0, 80, 8);
            let mut changes = CommitChangesState::new(
                &repository,
                test_ctx(),
                commit.commit_hash.clone(),
                TreeView::Tree,
            );
            changes.ensure_loaded();
            let mut buf = Buffer::empty(Rect::new(0, 0, 82, 8));
            CommitTab::new(test_ctx(), None, focused).render_changes(area, &mut buf, &mut changes);
            assert_eq!(bar(&buf), expected, "changes, focused {focused}");
            assert_eq!(thumb(&buf), Some(theme.divider_fg), "the diff's scrollbar");
            let mut files = CommitFilesState::new(&repository, &commit, TreeView::Tree);
            files.ensure_loaded();
            let mut buf = Buffer::empty(Rect::new(0, 0, 82, 8));
            CommitTab::new(test_ctx(), None, focused).render_files(area, &mut buf, &mut files);
            assert_eq!(bar(&buf), expected, "files, focused {focused}");
            assert_eq!(
                thumb(&buf),
                Some(theme.divider_fg),
                "the preview's scrollbar"
            );
        }
    }

    // A superproject with `sub` added, and a commit bumping its gitlink from the first commit to
    // the second inside it; the two gitlinks are returned.
    fn repository_with_a_bumped_submodule(
        path: &std::path::Path,
    ) -> (Repository, std::path::PathBuf, String, String) {
        let base = path.join("base");
        fs::create_dir(&base).unwrap();
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        fs::write(base.join("a.txt"), "one\n").unwrap();
        base_repo.add(&["a.txt"]);
        base_repo.commit("first", "2024-01-01");
        let first = base_repo.rev_parse_head();

        let superproject = path.join("super");
        fs::create_dir(&superproject).unwrap();
        let repo = GitRepository::new(&superproject);
        repo.init();
        git(
            &superproject,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                base.to_str().unwrap(),
                "sub",
            ],
        );
        repo.commit("add sub", "2024-01-02");

        let sub = superproject.join("sub");
        let sub_repo = GitRepository::new(&sub);
        fs::write(sub.join("a.txt"), "two\n").unwrap();
        sub_repo.add(&["a.txt"]);
        sub_repo.commit("second", "2024-01-03");
        let second = sub_repo.rev_parse_head();

        repo.add(&["sub"]);
        repo.commit("bump the submodule", "2024-01-04");
        let repository =
            Repository::load(&superproject, SortCommit::Chronological, None, false).unwrap();
        (repository, superproject, first, second)
    }

    #[test]
    fn test_submodule_panel_loads_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let (repository, _superproject, first, second) =
            repository_with_a_bumped_submodule(dir.path());
        let ec = crate::event::EventController::without_terminal();
        let tx = ec.sender();
        let ctx = test_ctx();
        let panel =
            |tx| SubmodulePanel::between(&repository, &ctx, "sub", &first, Some(&second), None, tx);
        // its commits load on another thread, said meanwhile
        let mut loading = panel(Some(&tx));
        assert!(loading.loading_since().is_some());
        assert!(loading.subjects().is_empty());
        loading.wait(&ctx);
        assert_eq!(loading.subjects(), ["second"]);
        // kept by the parent: the next time only its graph is laid out, on another thread too
        let mut again = panel(Some(&tx));
        assert!(again.loading_since().is_some());
        again.wait(&ctx);
        assert_eq!(again.subjects(), ["second"]);
        // without the app's sender, as in the tests, right away
        assert_eq!(panel(None).subjects(), ["second"]);
    }

    // The changes tab shows a submodule's commits beside the files, loaded in the background as
    // drawing polls them, then drawn without a border of their own, like the diff.
    #[test]
    fn test_changes_tab_draws_a_submodules_commits_once_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let (repository, _superproject, _first, _second) =
            repository_with_a_bumped_submodule(dir.path());
        let ctx = test_ctx();
        let head = repository.head_commit().unwrap();
        let mut state =
            CommitChangesState::new(&repository, ctx.clone(), head.clone(), TreeView::Tree);
        state.update_tree(|tree| tree.select_path("sub"));
        let ec = crate::event::EventController::without_terminal();
        state.ensure_loaded_in_background(&ec.sender());
        let loaded = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while state.loading_since().is_some() {
            assert!(std::time::Instant::now() < loaded, "never loaded");
            std::thread::sleep(std::time::Duration::from_millis(5));
            state.ensure_loaded_in_background(&ec.sender());
        }
        let area = Rect::new(0, 0, 100, 10);
        // as the details do before drawing
        state.set_submodule_height(area.height as usize);
        state.prepare_submodule_uploads();
        let mut buf = Buffer::empty(area);
        CommitTab::new(ctx, None, true).render_changes(area, &mut buf, &mut state);
        let screen: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let shown = |text: &str| screen.iter().any(|row| row.contains(text));
        assert!(shown("1 commit added") && shown("second"), "{screen:#?}");
    }

    // Entered while it loads, as after a refresh, the preview is entered once loaded, its keys
    // waiting for it meanwhile.
    #[test]
    fn test_preview_entered_once_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("a.txt"), "a\n").unwrap();
        std::fs::write(path.join("b.txt"), "one\ntwo\n").unwrap();
        repo.add(&["a.txt", "b.txt"]);
        repo.commit("c1", "2024-01-01");
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let head = repository.head_commit().unwrap();
        let (commit, changes) = repository.commit_detail(&head);
        let mut state = CommitFilesState::new(&repository, &commit, TreeView::Tree);
        state.set_commit(&commit, &changes, &Default::default());
        state.ensure_loaded();
        state.update_tree(|tree| tree.select_path("b.txt"));
        let ec = crate::event::EventController::without_terminal();
        state.ensure_loaded_in_background(&ec.sender());
        assert!(matches!(state.preview, Some(FilePreview::Loading(_))));

        assert!(state.enter());
        assert!(state.is_preview_focused());
        let loaded = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while matches!(state.preview, Some(FilePreview::Loading(_))) {
            assert!(std::time::Instant::now() < loaded, "never loaded");
            std::thread::sleep(std::time::Duration::from_millis(5));
            state.ensure_loaded_in_background(&ec.sender());
        }
        assert!(matches!(
            state.preview,
            Some(FilePreview::Text(LineCursor::Shown))
        ));
    }

    #[test]
    fn test_files_tab_shows_a_submodule_without_a_file_preview() {
        let dir = tempfile::tempdir().unwrap();
        let (repository, _superproject, _first, _second) =
            repository_with_a_bumped_submodule(dir.path());
        let head = repository.head_commit().unwrap();
        let commit = repository.commit(&head).unwrap().clone();
        let changes = repository.changes_work(None, &head)(&Cancel::default());
        let mut state = CommitFilesState::new(&repository, &commit, TreeView::Tree);
        state.set_commit(&commit, &changes.changes, &changes.gitlinks);
        state.ensure_loaded();
        state.update_tree(|tree| tree.select_path("sub"));
        state.ensure_loaded();
        assert!(matches!(state.preview, Some(FilePreview::Submodule)));
        assert_eq!(
            state.single_picked_file(),
            None,
            "a submodule is not a file for the one-file views"
        );
        // stepped to the parent, the tree isn't listed again: the gitlink is found again among
        // the paths the commit changed
        let parent = commit.parent_commit_hashes[0].clone();
        let parent_commit = repository.commit(&parent).unwrap().clone();
        let parent_changes = repository.changes_work(None, &parent)(&Cancel::default());
        state.set_commit(
            &parent_commit,
            &parent_changes.changes,
            &parent_changes.gitlinks,
        );
        state.ensure_loaded();
        state.update_tree(|tree| tree.select_path("sub"));
        state.ensure_loaded();
        assert!(matches!(state.preview, Some(FilePreview::Submodule)));
        assert_eq!(state.gitlinks_for, Some(parent));
    }

    #[test]
    fn test_a_bumped_submodule_is_found_after_it_leaves_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let (_, superproject, _first, _second) = repository_with_a_bumped_submodule(dir.path());
        // the submodule is gone from HEAD and the index, but its checkout is still there
        git(&superproject, &["rm", "--cached", "-q", "sub"]);
        let repo = GitRepository::new(&superproject);
        repo.commit("remove the submodule", "2024-01-05");

        let repository =
            Repository::load(&superproject, SortCommit::Chronological, None, false).unwrap();
        let bump = repository
            .all_commits()
            .iter()
            .find(|commit| commit.subject == "bump the submodule")
            .unwrap()
            .commit_hash
            .clone();
        let mut state = CommitChangesState::new(&repository, test_ctx(), bump, TreeView::Tree);
        state.ensure_loaded();
        let submodule = state.submodule.as_ref().expect("the submodule panel");
        assert_eq!(submodule.subjects(), ["second"]);
    }

    #[test]
    fn test_changes_of_a_bumped_submodule_list_its_commits() {
        let dir = tempfile::tempdir().unwrap();
        let (repository, _superproject, _first, _second) =
            repository_with_a_bumped_submodule(dir.path());
        let head = repository.head_commit().unwrap();
        let mut state =
            CommitChangesState::new(&repository, test_ctx(), head.clone(), TreeView::Tree);
        state.ensure_loaded();
        let submodule = state.submodule.as_ref().expect("the submodule panel");
        assert_eq!(submodule.subjects(), ["second"]);
        // the gitlink diff isn't shown, its commits are
        assert!(state.pane.diff().is_none());
        assert_eq!(
            state.single_picked_file(),
            None,
            "a submodule is not a file for the one-file views"
        );
    }

    fn visible(tree: &FileTreeState) -> Vec<&str> {
        tree.rows().iter().map(|r| r.path.as_ref()).collect()
    }

    fn selected(tree: &FileTreeState) -> &str {
        &tree.selected().unwrap().path
    }

    #[test]
    fn test_current_tab_titled_like_the_other_panels() {
        let theme = ColorTheme::default();
        for focused in [true, false] {
            let area = Rect::new(0, 0, 60, 1);
            let mut buf = Buffer::empty(area);
            render_tab_titles(
                DetailTab::Changes,
                focused,
                &[],
                vec![],
                &theme,
                area,
                &mut buf,
            );
            let row: String = (0..area.width).map(|x| buf[(x, 0)].symbol()).collect();
            let x = row.find("[4] Changes").unwrap() as u16;
            // the same title drawn like the other panels'
            let mut expected = Buffer::empty(area);
            crate::widget::style::panel_title("[4] Changes", [], focused, &theme)
                .render(area, &mut expected);
            assert_eq!(buf[(x, 0)], expected[(1, 0)], "focused: {focused}");
        }
    }

    #[test]
    fn test_commit_tabs() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::create_dir(repo_path.join("src"))?;
        fs::write(repo_path.join("src/a.rs"), "a\n")?;
        fs::write(
            repo_path.join("README"),
            "readme\nwith enough lines\nto detect\na rename\n",
        )?;
        fs::write(repo_path.join("image.bin"), b"\x00\x01binary")?;
        git.add(&["src/a.rs", "README", "image.bin"]);
        git.commit("first", "2024-01-01");
        fs::write(repo_path.join("src/a.rs"), "a\nchanged\n")?;
        crate::git::git_command()
            .args(["mv", "README", "DOC.md"])
            .current_dir(repo_path)
            .output()?;
        git.add(&["src/a.rs"]);
        git.commit("second", "2024-01-02");

        let repository = Repository::load(repo_path, SortCommit::Chronological, None, false)?;
        let commits = repository.all_commits();
        let (second, first) = (
            commits[0].commit_hash.clone(),
            commits[1].commit_hash.clone(),
        );

        // changes: under the root row like the local changes, expanded, starts on the first file,
        // a rename shows its source too
        let mut state =
            CommitChangesState::new(&repository, test_ctx(), second.clone(), TreeView::Tree);
        state.ensure_loaded();
        assert_eq!(
            visible(&state.tree),
            vec![ROOT_PATH, "src", "src/a.rs", "DOC.md"]
        );
        assert_eq!(selected(&state.tree), "src/a.rs");
        assert!(state.pane.diff().unwrap().raw.contains("+changed"));
        state.update_tree(|tree| {
            tree.navigate(UserEvent::GoToBottom);
        });
        // loaded once used, the diff before drawn meanwhile, no key acting on it
        assert!(state.pane.diff().is_none());
        let ec = crate::event::EventController::without_terminal();
        state.ensure_loaded_in_background(&ec.sender());
        assert!(state.pane.loading_since().is_some());
        let area = Rect::new(0, 0, 100, 12);
        let mut buf = Buffer::empty(area);
        CommitTab::new(test_ctx(), None, true).render_changes(area, &mut buf, &mut state);
        let drawn = crate::test_support::ui::dump(&buf);
        assert!(
            drawn.contains("changed") && !drawn.contains("README"),
            "{drawn}"
        );
        state.ensure_loaded();
        assert!(state
            .pane
            .diff()
            .unwrap()
            .raw
            .contains("rename from README"));

        // the root row shows the diff of the whole commit
        state.update_tree(|tree| {
            tree.navigate(UserEvent::GoToTop);
        });
        state.ensure_loaded();
        let raw = &state.pane.diff().unwrap().raw;
        assert!(raw.contains("+changed") && raw.contains("rename from README"));

        // changes: v selects the files between the ends, keeping them after it stops
        state.update_tree(|tree| tree.select_path("src/a.rs"));
        state.toggle_visual();
        state.update_tree(|tree| tree.navigate(UserEvent::NavigateDown));
        assert_eq!(
            selected(&state.tree),
            "DOC.md",
            "{:?}",
            visible(&state.tree)
        );
        assert!(
            state.picked.contains("src/a.rs") && state.picked.contains("DOC.md"),
            "{:?}",
            state.picked
        );
        state.toggle_visual();
        assert!(!state.is_tree_visual() && state.has_tree_selection());
        state.cancel_tree_visual();
        assert!(!state.has_tree_selection());

        // a picked directory is not expanded for the one-file views
        state.update_tree(|tree| tree.select_path("src"));
        state.toggle_visual();
        assert_eq!(state.single_picked_file(), None);
        state.cancel_tree_visual();

        // changes: folders collapse, and the diff follows the selection
        state.update_tree(|tree| tree.select_path("src"));
        state.update_tree(FileTreeState::toggle);
        assert_eq!(visible(&state.tree), vec![ROOT_PATH, "src", "DOC.md"]);
        state.ensure_loaded();
        let raw = &state.pane.diff().unwrap().raw;
        assert!(raw.contains("+changed") && !raw.contains("rename from README"));

        // the root commit is compared to the empty tree
        let mut state =
            CommitChangesState::new(&repository, test_ctx(), first.clone(), TreeView::Tree);
        state.ensure_loaded();
        assert!(state.pane.diff().unwrap().raw.contains("+a"));

        // files: collapsed by default, with a preview of the selected file
        let (second_commit, second_changes) = repository.commit_detail(&second);
        let mut state = CommitFilesState::new(&repository, &second_commit, TreeView::Tree);
        state.set_commit(&second_commit, &second_changes, &Default::default());
        state.ensure_loaded();
        let tree = state.tree.loaded().unwrap();
        assert_eq!(visible(tree), vec!["src", "DOC.md", "image.bin"]);
        assert!(matches!(state.preview, Some(FilePreview::Directory)));
        state.update_tree(FileTreeState::toggle);
        state.update_tree(|tree| {
            tree.navigate(UserEvent::NavigateDown);
        });
        assert_eq!(selected(state.tree.loaded().unwrap()), "src/a.rs");
        // loaded once used: before drawing on another thread, said meanwhile, and waited for
        // before a key acts on it
        assert!(state.preview.is_none());
        let ec = crate::event::EventController::without_terminal();
        state.ensure_loaded_in_background(&ec.sender());
        assert!(matches!(state.preview, Some(FilePreview::Loading(_))));
        state.ensure_loaded();
        assert!(
            matches!(&state.preview, Some(FilePreview::Text(_)))
                && state.text.lines() == ["a", "changed"]
        );
        // another file: the preview before drawn while it loads, no key acting on it
        state.update_tree(|tree| tree.navigate(UserEvent::NavigateDown));
        state.ensure_loaded_in_background(&ec.sender());
        assert!(matches!(state.preview, Some(FilePreview::Loading(_))));
        assert!(
            matches!(&state.shown_before, Some(FilePreview::Text(_)))
                && state.text.lines() == ["a", "changed"]
        );
        assert!(!state.has_text());
        let area = Rect::new(0, 0, 80, 6);
        let mut buf = Buffer::empty(area);
        CommitTab::new(test_ctx(), None, true).render_files(area, &mut buf, &mut state);
        let drawn = crate::test_support::ui::dump(&buf);
        assert!(
            drawn.contains("changed") && !drawn.contains("Loading"),
            "{drawn}"
        );
        state.update_tree(|tree| tree.navigate(UserEvent::NavigateUp));
        state.ensure_loaded();

        // files: v selects the rows too
        state.toggle_tree_visual();
        state.update_tree(|tree| tree.navigate(UserEvent::NavigateDown));
        assert!(state.has_tree_selection());
        state.toggle_tree_visual();
        assert!(!state.is_tree_visual() && state.has_tree_selection());
        state.cancel_tree_visual();
        assert!(!state.has_tree_selection());

        state.update_tree(|tree| {
            tree.navigate(UserEvent::GoToBottom);
        });
        state.ensure_loaded();
        assert!(matches!(state.preview, Some(FilePreview::Binary)));

        // another commit keeps the expanded directories and the selection
        state.update_tree(|tree| {
            tree.navigate(UserEvent::GoToTop);
        });
        state.update_tree(|tree| {
            tree.navigate(UserEvent::NavigateDown);
        });
        let (first_commit, first_changes) = repository.commit_detail(&first);
        state.set_commit(&first_commit, &first_changes, &Default::default());
        state.ensure_loaded();
        let tree = state.tree.loaded().unwrap();
        assert_eq!(
            visible(tree),
            vec!["src", "src/a.rs", "README", "image.bin"]
        );
        assert_eq!(selected(tree), "src/a.rs");
        assert!(matches!(&state.preview, Some(FilePreview::Text(_))));
        assert_eq!(state.text.lines(), ["a"]);

        Ok(())
    }

    #[test]
    fn test_files_follow_commits() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        let text = "some\nlines\nenough\nto rename\n";
        fs::write(path.join("a"), text)?;
        fs::write(path.join("b"), "b\n")?;
        git.add(&["a", "b"]);
        git.commit("add a and b", "2024-01-01");
        fs::write(path.join("a"), format!("{text}more\n"))?;
        git.add(&["a"]);
        git.commit("modify a", "2024-01-02");
        fs::create_dir(path.join("dir"))?;
        fs::write(path.join("dir/c"), "c\n")?;
        fs::remove_file(path.join("b"))?;
        git.add(&["dir/c", "b"]);
        git.commit("add dir/c, delete b", "2024-01-03");
        crate::git::git_command()
            .args(["mv", "a", "x"])
            .current_dir(path)
            .output()?;
        git.commit("rename a to x", "2024-01-04");

        let repository = Repository::load(path, SortCommit::Chronological, None, false)?;
        let hashes: Vec<CommitHash> = repository
            .all_commits()
            .iter()
            .map(|c| c.commit_hash.clone())
            .collect();
        let files = |state: &CommitFilesState| -> Vec<String> {
            state.paths.as_ref().unwrap().iter().cloned().collect()
        };
        let listed = |hash: &CommitHash| -> Vec<String> {
            let mut paths = repository.commit_tree(hash).0;
            paths.sort();
            paths
        };

        let (commit, changes) = repository.commit_detail(&hashes[0]);
        let mut state = CommitFilesState::new(&repository, &commit, TreeView::Tree);
        state.set_commit(&commit, &changes, &Default::default());
        state.ensure_loaded();
        // down to the first commit, then back up, without listing the files again
        let order = (1..hashes.len()).chain((0..hashes.len() - 1).rev());
        for i in order {
            let (commit, changes) = repository.commit_detail(&hashes[i]);
            state.set_commit(&commit, &changes, &Default::default());
            state.ensure_loaded();
            assert_eq!(files(&state), listed(&hashes[i]), "at commit {i}");
            let tree = state.tree.loaded().unwrap();
            assert!(tree
                .rows()
                .iter()
                .all(|r| r.is_dir() || listed(&hashes[i]).contains(&r.path.to_string())));
        }
        Ok(())
    }

    // Moving to another commit while the files of the one before load shows the files of the
    // commit moved to, not those loaded late.
    #[test]
    fn test_files_of_the_commit_moved_to_while_others_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        fs::write(path.join("a"), "a\n").unwrap();
        git.add(&["a"]);
        git.commit("add a", "2024-01-01");
        fs::write(path.join("b"), "b\n").unwrap();
        git.add(&["b"]);
        git.commit("add b", "2024-01-02");
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let hashes: Vec<CommitHash> = repository
            .all_commits()
            .iter()
            .map(|c| c.commit_hash.clone())
            .collect();
        let (newest, changes) = repository.commit_detail(&hashes[0]);
        let mut state = CommitFilesState::new(&repository, &newest, TreeView::Tree);
        state.set_commit(&newest, &changes, &Default::default());
        let ec = crate::event::EventController::without_terminal();
        state.ensure_loaded_in_background(&ec.sender());
        assert!(state.tree_loading.is_some());
        // its files listed, those of the commit before unknown yet
        let (oldest, changes) = repository.commit_detail(&hashes[1]);
        state.set_commit(&oldest, &changes, &Default::default());
        state.ensure_loaded();
        let files: Vec<&String> = state.paths.as_ref().unwrap().iter().collect();
        assert_eq!(files, ["a"]);
    }

    // Stepping to a commit next to the one shown works out its files from the changes between
    // them; their tree is built on another thread, not where the keys are handled, and git
    // isn't asked for them.
    #[test]
    fn test_files_stepped_to_build_their_tree_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        fs::write(path.join("a"), "a\n").unwrap();
        git.add(&["a"]);
        git.commit("add a", "2024-01-01");
        fs::write(path.join("b"), "b\n").unwrap();
        git.add(&["b"]);
        git.commit("add b", "2024-01-02");
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let hashes: Vec<CommitHash> = repository
            .all_commits()
            .iter()
            .map(|c| c.commit_hash.clone())
            .collect();
        let (oldest, changes) = repository.commit_detail(&hashes[1]);
        let mut state = CommitFilesState::new(&repository, &oldest, TreeView::Tree);
        state.set_commit(&oldest, &changes, &Default::default());
        state.ensure_loaded();
        // to its child, adding b
        let (newest, changes) = repository.commit_detail(&hashes[0]);
        state.set_commit(&newest, &changes, &Default::default());
        assert!(!state.is_tree_loaded());
        let ec = crate::event::EventController::without_terminal();
        state.ensure_loaded_in_background(&ec.sender());
        let job = state.tree_loading.take();
        let listed = job.expect("the tree built on another thread").wait();
        assert!(listed.gitlinks.is_none(), "worked out, not listed by git");
        state.show_listed(listed);
        assert!(state.is_tree_loaded());
        let files: Vec<&String> = state.paths.as_ref().unwrap().iter().collect();
        assert_eq!(files, ["a", "b"]);
    }

    // Moving to another file while the diff of the one before loads shows the diff of the file
    // moved to: it used to show the one before, loaded late.
    #[test]
    fn test_moving_while_a_diff_loads() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        fs::write(repo_path.join("b.txt"), "b\n")?;
        git.add(&["a.txt", "b.txt"]);
        git.commit("first", "2024-01-01");
        let repository = Repository::load(repo_path, SortCommit::Chronological, None, false)?;
        let first = repository.all_commits()[0].commit_hash.clone();
        let mut state = CommitChangesState::new(&repository, test_ctx(), first, TreeView::Tree);
        let ec = crate::event::EventController::without_terminal();
        let tx = ec.sender();
        state.update_tree(|tree| tree.select_path("a.txt"));
        state.ensure_loaded_in_background(&tx);
        state.update_tree(|tree| tree.select_path("b.txt"));
        state.ensure_loaded();
        assert!(state.pane.diff().unwrap().raw.contains("+++ b/b.txt"));
        Ok(())
    }

    #[test]
    fn test_diff_focus() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        let lines: Vec<String> = (1..=20).map(|n| format!("line {n}\n")).collect();
        fs::write(repo_path.join("f"), lines.concat())?;
        git.add(&["f"]);
        git.commit("first", "2024-01-01");
        let mut changed = lines.clone();
        changed[1] = "two\n".into();
        changed[17] = "eighteen\n".into();
        fs::write(repo_path.join("f"), changed.concat())?;
        git.add(&["f"]);
        git.commit("second", "2024-01-02");

        let repository = Repository::load(repo_path, SortCommit::Chronological, None, false)?;
        let second = repository.all_commits()[0].commit_hash.clone();
        let mut state = CommitChangesState::new(&repository, test_ctx(), second, TreeView::Tree);
        state.ensure_loaded();

        // enter goes into the hunks, then the lines of the selected one; back goes out
        assert!(!state.pane.is_focused());
        assert!(state.pane.enter());
        assert_eq!(
            state.pane.selected_text().unwrap().lines().nth(2),
            Some("-line 2")
        );
        state.pane.step(Step::Next);
        assert!(state.pane.selected_text().unwrap().contains("+eighteen"));
        state.pane.enter();
        assert!(state.pane.is_selecting_lines());
        assert_eq!(state.pane.selected_text().as_deref(), Some("line 18"));
        state.pane.step(Step::Next);
        assert_eq!(state.pane.selected_text().as_deref(), Some("eighteen"));
        assert!(state.pane.back() && state.pane.back() && !state.pane.back());

        // searching selects the line matched, from the row the keys are on
        let from = state.pane.selected_row();
        assert!(!state.pane.search(
            "TWO",
            from,
            SearchDirection::Current,
            SearchOptions::default()
        ));
        assert!(state.pane.search(
            "two",
            from,
            SearchDirection::Current,
            SearchOptions::default()
        ));
        assert_eq!(state.pane.selected_text().as_deref(), Some("two"));
        let from = state.pane.selected_row();
        assert!(state.pane.search(
            "line 1",
            from,
            SearchDirection::Next,
            SearchOptions::default()
        ));
        let from = state.pane.selected_row();
        assert!(state.pane.search(
            "line 1",
            from,
            SearchDirection::Previous,
            SearchOptions::default()
        ));

        // applying the added line to a working tree going back to the first commit
        fs::write(repo_path.join("f"), lines.concat())?;
        let from = state.pane.selected_row();
        state.pane.search(
            "eighteen",
            from,
            SearchDirection::Current,
            SearchOptions::default(),
        );
        let patch = state
            .pane
            .selected_patch(crate::git::PatchDirection::Forward)
            .unwrap();
        let task = crate::git::GitTask {
            commands: vec![crate::git::GitCommand::Apply.args(["-"])],
            input: Some(patch),
            ..Default::default()
        };
        crate::git::run_task(repo_path, &task)?;
        let mut expected = lines.clone();
        expected.insert(18, "eighteen\n".into());
        assert_eq!(fs::read_to_string(repo_path.join("f"))?, expected.concat());
        Ok(())
    }

    #[test]
    fn test_preview_focus() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("f"), "one\n\ttwo\nthree\n")?;
        git.add(&["f"]);
        git.commit("first", "2024-01-01");
        let repository = Repository::load(repo_path, SortCommit::Chronological, None, false)?;
        let commit = repository.all_commits()[0].clone();
        let (_, changes) = repository.commit_detail(&commit.commit_hash);
        let mut state = CommitFilesState::new(&repository, &commit, TreeView::Tree);
        state.set_commit(&commit, &changes, &Default::default());
        state.ensure_loaded();

        // enter focuses the preview on its first line, lines are copied as in the file
        assert!(state.enter() && state.is_preview_focused());
        assert_eq!(state.selected_text().as_deref(), Some("one"));
        // the lines its link points at, from 1: the selected one, or those selected
        assert_eq!(state.selected_lines(), Some(1..=1));
        state.toggle_visual();
        state.step(Step::Next);
        assert_eq!(state.selected_lines(), Some(1..=2));
        state.cancel_visual();
        assert_eq!(state.selected_text().as_deref(), Some("\ttwo"));
        state.step(Step::Last);
        state.step(Step::Next);
        assert_eq!(state.selected_text().as_deref(), Some("three"));

        // searching goes around from the line the keys are on, from the last one on to the first
        let from = state.preview_selected_row();
        assert!(state.search_preview("o", from, SearchDirection::Next, SearchOptions::default()));
        assert_eq!(state.selected_text().as_deref(), Some("one"));
        let from = state.preview_selected_row();
        assert!(state.search_preview("o", from, SearchDirection::Next, SearchOptions::default()));
        assert_eq!(state.selected_text().as_deref(), Some("\ttwo"));
        let from = state.preview_selected_row();
        assert!(!state.search_preview(
            "zzz",
            from,
            SearchDirection::Next,
            SearchOptions::default()
        ));
        assert!(state.back() && !state.back());
        assert_eq!(state.selected_text(), None);
        Ok(())
    }

    #[test]
    fn test_changes_tree_looks_like_the_local_changes() -> Result<(), Box<dyn std::error::Error>> {
        use crate::widget::local_changes::LocalChangesState;
        let dir = tempfile::tempdir()?;
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        git.commit("first", "2024-01-01");
        fs::create_dir(path.join("src"))?;
        fs::write(path.join("src/a.rs"), "a\n")?;
        fs::write(path.join("b"), "b\n")?;
        git.add(&["src/a.rs", "b"]);

        // the same files, staged then committed, give the same rows
        let names = |rows: &[crate::path_tree::FileTreeRow]| -> Vec<String> {
            rows.iter()
                .map(|r| format!("{}{}", r.depth, r.name))
                .collect()
        };
        let repository = Repository::load(path, SortCommit::Chronological, None, false)?;
        let mut local = LocalChangesState::load(&repository);
        local.focus_section(crate::widget::local_changes::LocalChangesSection::Staged);
        let local_rows = names(local.rows());
        git.commit("second", "2024-01-02");
        let repository = Repository::load(path, SortCommit::Chronological, None, false)?;
        let head = repository.head_commit().unwrap();
        let state = CommitChangesState::new(&repository, test_ctx(), head, TreeView::Tree);
        assert_eq!(names(state.tree.rows()), local_rows);
        Ok(())
    }
}
#[cfg(test)]
mod probe_scan {
    use super::*;
    use crate::git::{Commit, Head};
    #[test]
    fn probe_diff_work_scan() {
        let parent = CommitHash::from("p000000000000000000000000000000000000000");
        let head = CommitHash::from("h000000000000000000000000000000000000000");
        let commits = vec![
            Commit { commit_hash: head.clone(), parent_commit_hashes: vec![parent.clone()], ..Default::default() },
            Commit { commit_hash: parent, ..Default::default() },
        ];
        let repository = Repository::new(std::path::PathBuf::new(), crate::git::GitFiles::default(), commits, Default::default(), Head::None);
        let changes: Vec<FileChange> = (0..100_000)
            .map(|i| match i % 10 {
                0 => FileChange::Move { from: format!("old/d{}/f{i}.rs", i % 100), to: format!("src/d{}/f{i}.rs", i % 100) },
                _ => FileChange::Modify { path: format!("src/d{}/f{i}.rs", i % 100) },
            })
            .collect();
        let files = CommitFiles::of(&changes, &Default::default(), TreeView::Tree);
        let mut state = CommitChangesState::with_files(&repository, crate::test_support::ui::test_ctx(), None, head, files);
        for (label, path) in [("file row", "src/d5/f5.rs"), ("top row", ":/")] {
            state.update_tree(|t| t.select_path(path));
            let mut best = std::time::Duration::MAX;
            for _ in 0..10 {
                state.pane.set_diff(None);
                let t = std::time::Instant::now();
                let work = state.diff_work(None);
                best = best.min(t.elapsed());
                drop(work);
            }
            eprintln!("PROBE {label}: {best:?} per move (best of 10)");
        }
    }
}
