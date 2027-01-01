mod commit;
mod conflict;

use std::{borrow::Cow, collections::BTreeMap, path::PathBuf, rc::Rc, sync::Arc, time::Instant};

use commit::render_commit;
pub use commit::CommitDraft;
pub use conflict::ConflictItem;
use conflict::{render_conflict, ConflictPanel};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent},
    layout::{Constraint, Flex, Layout, Rect},
    style::{Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use rustc_hash::FxHashSet;

use crate::{
    background::{Cancel, Job, Loads},
    context::AppContext,
    event::{AppEvent, Sender},
    git::{
        submodule_gitlink_at, submodule_info, AfterTask, CommitHash, CommitTemplate, ConflictSide,
        DiffOf, DiffWork, FilesSnapshot, GitCommand, GitTask, LocalChangeFile, LocalChangeStatus,
        LocalChanges, Operation, PatchDirection, Repository, Seen, WorkTree,
    },
    keybind::UserEvent,
    keys::{Availability, KeyList, Keys},
    layout::{fit_size, Direction, Edge, Panel, RowMap, Target, ZoomPanel},
    path_tree::{path_contains, FileTree, FileTreeRow},
    pointer::OnPicks,
    search::{SearchKind, SearchOptions, SearchOutcome},
    widget::{
        conflict::{side_names, ConflictSides, ConflictView, RowKind},
        diff::{filler, Step, CONVERTED_DIFF},
        diff_pane::{register_diff_keys, DiffPane},
        file_tree::{
            ancestors, find_next, render_tree, replaced_note, Entry, FileTreeState, Folders,
            LineCounts, Root, TreeCursor, TreeSelection, TreeView,
        },
        git_dialog::{CommitKind, CommitPreview, GitDialog, StashFile},
        style::{
            badge, badged_panel_title, check_mark, divider, loading_note, mark_selected_bar,
            panel_title, picked_note, placeholder, render_border_buttons, render_panel,
            render_panel_scrollbar, tree_panel_width, warned_panel_title,
        },
        submodule::{submodule_key, SubmodulePanel},
        text_area::{Caret, Lines, TextArea},
        tree_query::{type_query, QueryKind, SearchDirection, Toward, TreeQuery},
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalChangesSection {
    Unstaged,
    Staged,
}

// What shows beside the files: the diff of the selected row, the sides of a conflicted file (a
// conflicted submodule too, resolving it coming first), or a submodule's own commits in place of
// its gitlink diff.
#[derive(Debug)]
enum Beside<'a> {
    Diff,
    // loading on another thread, see `load_conflict`
    // with the choice to show once loaded
    ConflictLoading(Job<ConflictView>, ConflictItem),
    Conflict(ConflictPanel),
    // what it compares read on another thread, see `prepare_diff`
    SubmoduleReading(Job<Option<SubmoduleGitlinks>>),
    Submodule(Box<SubmodulePanel<'a>>),
}

// The two gitlinks a section compares for a submodule, and the files uncommitted in it, see
// `LocalChangesState::submodule_work`.
#[derive(Debug)]
struct SubmoduleGitlinks {
    from: String,
    to: Option<String>,
    uncommitted: Option<usize>,
}

// What the state asks the app for, once the event is handled: a git command run in the
// background (like continuing a rebase), a popup confirming one (like a commit), or an editor
// or merge tool run in place of the app.
#[derive(Debug)]
pub enum Request {
    Task(GitTask),
    Dialog(GitDialog),
    External(ExternalRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalRequest {
    // absolute paths, one at a line, from 1, from the diff
    Editor(Vec<PathBuf>, Option<usize>),
    // a path relative to the top of the working tree
    MergeTool(String),
}

// The box of the commit section the keys go to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CommitField {
    #[default]
    Summary,
    Description,
}

// What a key needs loaded before it acts on it, see `LocalChangesState::needs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Needs {
    Nothing,
    // the files, reloading after staging or a change outside the app
    Files,
    // the files, and the diff, conflict or submodule beside them
    Beside,
}

// Where the keys go on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    // the files of the current section
    Files,
    // the submodule panel beside the files, shown in place of the gitlink diff
    Submodule,
    // the panel beside the files: the hunks or lines of the diff (see `DiffPane`), or the
    // choices of the conflict panel shown instead for a conflicted file
    Side,
    // the commit section, on one of its boxes; back in it, the summary is selected
    Commit(CommitField),
    // typing the message into a box of the commit section
    Typing(CommitField),
}

// A file section: its tree of files, search and filter, and picked rows.
#[derive(Debug)]
struct Section {
    // the root row, then the directories (expanded by default) and files
    tree: FileTreeState,
    // the search and filter, applying to this section only
    query: TreeQuery,
    // the rows picked with `v`, which actions apply to instead of the cursor
    picked: TreeSelection,
    counts: LineCounts,
}

impl Section {
    // Its files' tree, loaded with them, see `FilesSnapshot`.
    fn new(tree: FileTree) -> Self {
        Self {
            tree: FileTreeState::new(tree, Folders::Open, Root::Shown, TreeView::Tree),
            query: TreeQuery::default(),
            picked: TreeSelection::default(),
            counts: LineCounts::default(),
        }
    }
}

// The files loaded again after a change, and the error of the change, see `change_files`; None
// when `git status` failed, its error the result's then, the files shown left as they are.
#[derive(Debug)]
struct ReloadedFiles {
    result: Result<(), String>,
    files: Option<FilesSnapshot>,
    after: AfterChange,
}

// What a change of the files does once it succeeded, known only then when it runs on another
// thread, see `change_files`.
#[derive(Debug, Clone, Copy)]
enum AfterChange {
    Nothing,
    // the picks of the section, staged or unstaged: kept when refused, to try again
    ClearPicks(LocalChangesSection),
}

// What is kept of the page while it isn't shown, or across a refresh.
#[derive(Debug, Clone)]
pub struct LocalChangesSnapshot {
    pub section: LocalChangesSection,
    pub selected_path: Option<String>,
    // boxed to keep the refresh context small
    pub commit_draft: Box<CommitDraft>,
    // what had the keys, put back once the page is loaded again
    focus: Focus,
    // how each section shows its files: as a list or a tree, the folders opened or closed, the
    // filter, the rows picked; over no files, the files loaded then go under it, a visual
    // selection going on from the path it started on. Boxed like the draft
    sections: Box<[SectionSnapshot; 2]>,
}

// What a section keeps while the page isn't shown, see `LocalChangesSnapshot::sections`.
#[derive(Debug, Clone)]
struct SectionSnapshot {
    tree: FileTreeState,
    picked: TreeSelection,
    // the path a visual selection started on
    visual_start: Option<Arc<str>>,
}

impl LocalChangesSnapshot {
    // The page as it is opened the first time, with the message kept as the app last quit.
    pub fn with_message(message: &str) -> Self {
        let mut snapshot = Self::default();
        snapshot.commit_draft.set_message(message);
        snapshot
    }

    #[cfg(test)]
    pub fn commit_draft_message(&self) -> String {
        self.commit_draft.message()
    }
}

impl Default for LocalChangesSnapshot {
    // the page as it is opened the first time
    fn default() -> Self {
        Self {
            section: LocalChangesSection::Unstaged,
            selected_path: None,
            commit_draft: Box::default(),
            focus: Focus::Files,
            sections: Box::new([(); 2].map(|()| {
                let section = Section::new(FileTree::default());
                SectionSnapshot {
                    tree: section.tree,
                    picked: section.picked,
                    visual_start: None,
                }
            })),
        }
    }
}

#[derive(Debug)]
pub struct LocalChangesState<'a> {
    repository: &'a Repository,
    // what the submodule panel draws its graph with, and the config everywhere
    ctx: Rc<AppContext>,
    // the paths of local changes are relative to it
    changes: Arc<LocalChanges>,
    // the paths in `changes`, as loaded with them, see `FilesSnapshot::count`
    change_count: usize,
    // the unstaged and the staged section, see `LocalChangesSection`
    sections: [Section; 2],
    section: LocalChangesSection,
    // where the keys were sent; the diff keeps whether it has them itself, see `focus`
    chosen: Focus,
    // the diff beside the files, its selected hunk or line and scroll (or that of the conflict
    // sides)
    pane: DiffPane,
    // searching the diff while it has the focus
    diff_query: TreeQuery,

    // the message, and amending
    draft: CommitDraft,
    // what the view is to ask the app for once the event is handled, see `take_request`
    request: Option<Request>,
    // the cursor moved to another row, whose diff loads once used, see `move_cursor`
    diff_stale: bool,
    // when the diff of the selected folder or root row loads again, once typing a filter that
    // changes its files settles, see `apply_query_change`
    diff_due: Option<Instant>,
    // the fingerprint of the files as loaded, see `reload_if_changed`
    files_stamp: u64,
    // the app's, to load the files after a change and what shows beside them on another thread, the
    // screen keeping up meanwhile, see `reload`
    tx: Sender,
    // the files loading after a change (staging, unstaging) made on the same thread before them,
    // with its error; shown once loaded, see `change_files`
    files_loading: Option<Job<ReloadedFiles>>,
    // when the files last started loading after a change, see `reload_if_changed`
    reloaded: Instant,
    // what shows beside the files, see `prepare_diff`
    beside: Beside<'a>,
    // the submodule panel shown before, keyed by what it shows, to reuse when selected again
    submodule_cache: Option<(String, SubmodulePanel<'a>)>,
}

// What the keys act on, see `LocalChangesState::needs`.
impl Loads for LocalChangesState<'_> {
    fn acts_on_loading(&self, event: UserEvent) -> bool {
        match self.needs(event) {
            Needs::Nothing => false,
            Needs::Files => self.files_loading.is_some(),
            Needs::Beside => self.files_loading.is_some() || self.is_beside_loading(),
        }
    }

    // Waits for it while it loads, and loads the diff of a row moved to, which it doesn't yet.
    fn load_for(&mut self, event: UserEvent) {
        match self.needs(event) {
            Needs::Nothing => {}
            Needs::Files => self.load_stale_files(),
            Needs::Beside => self.load_stale_diff(),
        }
    }
}

impl<'a> LocalChangesState<'a> {
    #[cfg(test)]
    pub fn load(repository: &'a Repository) -> Self {
        let ctx = crate::test_support::ui::test_ctx();
        let mut state = Self::restore(repository, ctx, None, Sender::unheard());
        state.load_stale_diff();
        state
    }

    // Loads the page as it was in `snapshot`, loading the diff once, for the selected file: on
    // another thread through `tx`, which wakes the app up to show it, like the files and the diffs
    // after it.
    pub fn restore(
        repository: &'a Repository,
        ctx: Rc<AppContext>,
        snapshot: Option<LocalChangesSnapshot>,
        tx: Sender,
    ) -> Self {
        let (
            FilesSnapshot {
                changes,
                count: change_count,
                trees,
                stamp: files_stamp,
                ..
            },
            seen,
        ) = repository.take_loaded_local_changes();
        let sections = match &snapshot {
            Some(snapshot) => std::array::from_fn(|i| {
                let SectionSnapshot {
                    tree,
                    picked,
                    visual_start,
                } = &snapshot.sections[i];
                let mut tree = tree.with_tree(trees[i].clone());
                tree.set_visual_start_path(visual_start.as_deref());
                let mut picked = picked.clone();
                // the rows it covers may have changed, see `Picks::keep_visual`
                if tree.is_visual() {
                    picked.keep_visual();
                }
                Section {
                    tree,
                    query: TreeQuery::default(),
                    picked,
                    counts: LineCounts::default(),
                }
            }),
            None => trees.map(Section::new),
        };
        let section = snapshot
            .as_ref()
            .map_or(LocalChangesSection::Unstaged, |s| s.section);
        let mut state = Self {
            repository,
            ctx,
            changes,
            change_count,
            sections,
            section,
            chosen: Focus::Files,
            pane: DiffPane::new(tx.clone()),
            diff_query: TreeQuery::default(),
            draft: CommitDraft::default(),
            request: None,
            diff_stale: false,
            diff_due: None,
            files_stamp,
            tx,
            files_loading: None,
            reloaded: Instant::now(),
            beside: Beside::Diff,
            submodule_cache: None,
        };
        let focus = snapshot.as_ref().map(|snapshot| snapshot.focus);
        if let Some(snapshot) = snapshot {
            state.draft = *snapshot.commit_draft;
            if let Some(path) = snapshot.selected_path {
                state.tree_mut().select_path(&path);
            }
        }
        state.drop_gone_picks();
        // after the draft, filling the message only when it is empty, like MERGE_MSG on conflicts
        state.prepare_message();
        state.sync_amend();
        state.offer_resolved_commit();
        // shown before, they may be out of date
        if seen == Seen::Again || state.needs_reload() {
            state.reload();
        }
        state.load_diff();
        // the loaded diff and the submodule panel show what the focus may be on
        if let Some(focus) = focus {
            state.restore_focus(focus);
        }
        state
    }

    // Puts the keys back where they were: in the diff, the submodule panel or the commit section,
    // a box being typed into staying selected rather than typed into again.
    fn restore_focus(&mut self, focus: Focus) {
        match focus {
            Focus::Files => self.focus_files(),
            Focus::Side => {
                self.focus_files();
                self.pane.enter();
            }
            Focus::Submodule => self.chosen = Focus::Submodule,
            Focus::Commit(field) => self.chosen = Focus::Commit(field),
            Focus::Typing(field) => self.chosen = Focus::Commit(field),
        }
    }

    // What to restore of the page, after a refresh or coming back to it.
    pub fn snapshot(&self) -> LocalChangesSnapshot {
        LocalChangesSnapshot {
            section: self.section,
            selected_path: self.selected_path(),
            commit_draft: Box::new(self.draft.clone()),
            focus: self.focus(),
            sections: Box::new(self.sections.each_ref().map(|s| SectionSnapshot {
                tree: s.tree.with_tree(FileTree::default()),
                picked: s.picked.clone(),
                visual_start: s.tree.visual_start_path(),
            })),
        }
    }

    pub fn count(&self) -> usize {
        self.change_count
    }

    pub fn conflicts(&self) -> usize {
        self.changes.conflicts()
    }

    pub fn focus_section(&mut self, section: LocalChangesSection) {
        self.focus_files();
        if self.section != section {
            self.section = section;
            self.load_diff();
        }
    }

    // The path of the selected file, not a directory.
    pub fn selected_file(&self) -> Option<&str> {
        match self.selected_row()?.entry()? {
            Entry::File(path) => Some(path),
            Entry::Dir(_) | Entry::FileAndDir(_) => None,
        }
    }

    // The one file an action on a single file works on: the selected file, or the one picked file.
    // A picked directory is not expanded, and several picks leave no one file.
    pub fn single_target_file(&self) -> Option<&str> {
        if self.picked().is_empty() {
            return self.selected_file();
        }
        let _ = self.picked().single_path()?;
        self.picked_files().next().map(|file| file.path.as_ref())
    }

    // What the timeline is of: that file, or the selected folder, its path ending with a slash; not
    // the root, whose commits are the graph's.
    pub fn timeline_path(&self) -> Option<String> {
        let folder = self
            .selected_row()
            .filter(|row| row.is_dir() && !row.is_root() && self.picked().is_empty());
        match folder {
            Some(row) => Some(format!("{}/", row.path)),
            None => self.single_target_file().map(String::from),
        }
    }

    // The picked files, in the order picked: looked up by their paths, as asked on each draw with
    // 100k+ files changed, see `FileTree::file_index`; a picked directory is none.
    fn picked_files(&self) -> impl Iterator<Item = &LocalChangeFile> {
        let files = self.files();
        self.picked().iter().filter_map(move |path| {
            let file = files.get(self.tree().file_index(path)?)?;
            // exactly, as `nested/`, an untracked repository, is picked as `nested`
            (file.path == path).then_some(file)
        })
    }

    pub fn selected_path(&self) -> Option<String> {
        self.selected_row().map(|row| row.path.to_string())
    }

    pub fn is_editing(&self) -> bool {
        matches!(self.focus(), Focus::Typing(_))
    }

    // Where the keys go: beside the files, the diff has them while it selects a hunk or line, like
    // in the details, and the conflict panel once entered.
    fn focus(&self) -> Focus {
        match self.chosen {
            Focus::Files | Focus::Side if self.conflict().is_none() && !self.shows_submodule() => {
                if self.pane.is_focused() {
                    Focus::Side
                } else {
                    Focus::Files
                }
            }
            focus => focus,
        }
    }

    // Selecting hunks or lines in the diff.
    pub fn is_diff_focused(&self) -> bool {
        self.focus() == Focus::Side && self.conflict().is_none()
    }

    // Scrolling the submodule panel shown in place of a gitlink diff.
    pub fn is_submodule_focused(&self) -> bool {
        self.focus() == Focus::Submodule
    }

    #[cfg(test)]
    fn is_selecting_lines(&self) -> bool {
        self.is_diff_focused() && self.pane.is_selecting_lines()
    }

    // What `selected_diff_text` is of, see `DiffPane::selected_name`.
    pub fn selected_diff_name(&self) -> &'static str {
        self.pane.selected_name()
    }

    // What the view is to ask the app for, once the event is handled.
    pub fn take_request(&mut self) -> Option<Request> {
        self.request.take()
    }

    #[cfg(test)]
    fn take_task(&mut self) -> Option<GitTask> {
        match self.request.take() {
            Some(Request::Task(task)) => Some(task),
            other => std::mem::replace(&mut self.request, other).and(None),
        }
    }

    #[cfg(test)]
    fn dialog(&self) -> Option<&GitDialog> {
        match &self.request {
            Some(Request::Dialog(dialog)) => Some(dialog),
            _ => None,
        }
    }

    #[cfg(test)]
    fn dialog_mut(&mut self) -> Option<&mut GitDialog> {
        match &mut self.request {
            Some(Request::Dialog(dialog)) => Some(dialog),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn take_dialog(&mut self) -> Option<GitDialog> {
        match self.request.take() {
            Some(Request::Dialog(dialog)) => Some(dialog),
            other => std::mem::replace(&mut self.request, other).and(None),
        }
    }

    // Runs the git command asked for as the app does, see `App::finish_task`, then reloads.
    #[cfg(test)]
    fn run_task(&mut self) -> Result<(), String> {
        let path = self.repository.path().to_path_buf();
        let task = self.take_task().expect("a git command to run");
        let head = crate::git::read_head_commit(&path);
        let result = crate::git::run_task(&path, &task);
        if task.input.is_some() && crate::git::read_head_commit(&path) != head {
            self.clear_draft();
        }
        self.reload_repository();
        result
    }

    // Loads the repository and the page again, as the app does after a git command or a change
    // made outside; the repository is leaked, as tests keep the page.
    #[cfg(test)]
    fn reload_repository(&mut self) {
        let sort = crate::git::SortCommit::Chronological;
        let repository = Repository::load(self.repository.path(), sort, None).unwrap();
        *self = Self::restore(
            Box::leak(Box::new(repository)),
            self.ctx.clone(),
            Some(self.snapshot()),
            self.tx.clone(),
        );
        self.load_stale_diff();
    }

    // Whether the files are being picked from where the visual selection started.
    pub fn is_visual(&self) -> bool {
        self.tree().is_visual()
    }

    // Selects the nearest line on the other side of the diff side by side, for h or l; false when
    // there is none, see `DiffPane::switch_side`.
    pub fn switch_diff_side(&mut self, event: UserEvent) -> bool {
        self.is_diff_focused() && self.pane.switch_side(event)
    }

    // Starts or ends a visual selection, picking the rows from where it started to the selected
    // one.
    pub fn toggle_visual(&mut self) {
        if self.is_diff_focused() {
            self.pane.toggle_range();
            return;
        }
        if self.is_commit_focused() {
            return;
        }
        let section = self.current_mut();
        section.picked.toggle_visual(&mut section.tree);
    }

    fn sync_visual_picks(&mut self) {
        let section = self.current_mut();
        section.picked.sync_visual(&section.tree);
    }

    // Clears the picked rows of the current section. Returns false when there were none.
    pub fn clear_picks(&mut self) -> bool {
        let section = self.current_mut();
        let had_picks = !section.picked.is_empty();
        section.picked.clear(&mut section.tree);
        had_picks
    }

    fn picked(&self) -> &TreeSelection {
        &self.current().picked
    }

    pub fn picked_paths(&self) -> Vec<String> {
        self.picked().paths()
    }

    // The files actions apply to: those in the picked rows, or else in the row under the cursor.
    // Only files passing the filter are included.
    fn target_files(&self) -> Vec<&LocalChangeFile> {
        if self.picked().is_empty() {
            return match self.selected_row() {
                Some(row) => self.row_files(row),
                None => Vec::new(),
            };
        }
        self.files()
            .iter()
            .filter(|f| self.picked().contains_under(&f.path))
            .filter(|f| self.tree().keeps(&f.path))
            .collect()
    }

    // Asks which files to stash, the picked ones checked, or else all of them, and for a message.
    pub fn start_stash(&mut self) -> Result<(), String> {
        if self.count() == 0 {
            return Err("No local changes to stash".into());
        }
        let picked: FxHashSet<&str> = if self.picked().is_empty() {
            FxHashSet::default()
        } else {
            let targets = self.target_files();
            if targets.is_empty() {
                return Err("No local changes in the picked files".into());
            }
            targets.iter().map(|f| f.path.as_ref()).collect()
        };
        // each file once, staged and unstaged
        let mut files: BTreeMap<&str, StashFile> = BTreeMap::new();
        for f in self.changes.unstaged.iter().chain(&self.changes.staged) {
            files.entry(&f.path).or_insert_with(|| StashFile {
                path: f.path.clone(),
                // the unstaged change's, as it comes first
                symbol: f.status.symbol(),
                checked: picked.is_empty() || picked.contains(f.path.as_str()),
                staged_removal: false,
            });
        }
        for f in &self.changes.staged {
            if matches!(
                f.status,
                LocalChangeStatus::Deleted | LocalChangeStatus::Renamed
            ) {
                files
                    .entry(&f.path)
                    .and_modify(|file| file.staged_removal = true);
            }
        }
        let files = files.into_values().collect();
        self.request = Some(Request::Dialog(GitDialog::stash(
            files,
            self.repository.hides_untracked(),
        )));
        Ok(())
    }

    // Asks for confirmation to discard the selected unstaged line, hunk, file or directory.
    pub fn request_discard(&mut self) -> Result<(), String> {
        if matches!(self.focus(), Focus::Commit(_) | Focus::Typing(_))
            || self.is_conflict_focused()
            || self.section != LocalChangesSection::Unstaged
        {
            return Ok(());
        }
        let Some(row) = self.selected_row() else {
            return Ok(());
        };
        let path = if !self.picked().is_empty() && !self.is_diff_focused() {
            match self.target_files().len() {
                1 => "1 picked file".into(),
                count => format!("{count} picked files"),
            }
        } else if row.is_root() && self.tree().filter().is_none() {
            "all files".to_string()
        } else if row.is_root() {
            // the files the filter leaves, see `row_files`
            format!("the {} files filtered", self.target_files().len())
        } else {
            row.path.to_string()
        };
        // the staged changes stay, see `discard_task`
        let target = if self.is_diff_focused() {
            format!("the unstaged {} of", self.pane.selected_name())
        } else {
            "the unstaged changes to".into()
        };
        let Some(task) = self.discard_task()? else {
            return Ok(());
        };
        let mut intro = vec![format!("Discard {target} {path}")];
        // a file and a folder of one path, see `RowKind::Replaced`: the one before comes back, the
        // other goes, with all in it
        if !self.is_diff_focused() {
            let replaced = (self.target_files().into_iter())
                .filter(|f| matches!(self.tree().entry(&f.path), Entry::FileAndDir(_)));
            intro.extend(replaced.map(|f| match f.status {
                LocalChangeStatus::Deleted => format!(
                    "{} goes back to being a file: the folder and the files in it are deleted",
                    f.path
                ),
                _ => format!(
                    "{} goes back to being a folder: the file is deleted",
                    f.path
                ),
            }));
        }
        // in the diff, the lines discarded are those selected in it
        let files = match self.is_diff_focused() {
            true => vec![],
            false => self.target_files(),
        };
        let counts = &self.sections[self.section as usize].counts;
        let files = files.into_iter().map(|f| (f.clone(), counts.of(&f.path)));
        let dialog = GitDialog::discard(intro, files.collect(), task);
        self.request = Some(Request::Dialog(dialog));
        Ok(())
    }

    // Unstaged changes are between the index and the working tree, so discarding reverts the
    // working tree; None when there is nothing to discard.
    fn discard_task(&self) -> Result<Option<GitTask>, String> {
        let task = |commands, input| GitTask {
            commands,
            input,
            running: "Discarding changes".into(),
            done: "Discarded changes".into(),
            // in the diff, the page stays on it
            after: if self.is_diff_focused() {
                AfterTask::KeepView
            } else {
                AfterTask::Reload
            },
            ..Default::default()
        };
        if self.is_diff_focused() {
            // the other changed lines stay in the working tree, like when unstaging from the index
            let patch = self.pane.selected_patch(PatchDirection::Reverse);
            let apply = GitCommand::Apply.args(["--whitespace=nowarn", "--reverse", "-"]);
            return Ok(patch.map(|patch| task(vec![apply], Some(patch))));
        }

        let files = self.target_files();
        let with_status = |status: Option<LocalChangeStatus>| -> Vec<&str> {
            files
                .iter()
                .filter(|f| match status {
                    Some(status) => f.status == status,
                    None => !matches!(
                        f.status,
                        LocalChangeStatus::Untracked | LocalChangeStatus::Conflicted
                    ),
                })
                .map(|f| f.path.as_ref())
                .collect()
        };
        let commands = self.repository.discard_commands(
            &with_status(None),
            &with_status(Some(LocalChangeStatus::Untracked)),
            &with_status(Some(LocalChangeStatus::Conflicted)),
        )?;
        Ok((!commands.is_empty()).then(|| task(commands, None)))
    }

    // Asks the view to open the picked files, or the file under the cursor, in the editor.
    pub fn request_edit(&mut self) -> Result<(), String> {
        if self.is_commit_focused() {
            self.edit_message();
            return Ok(());
        }
        let files: Vec<Cow<str>> = self.editable_files().collect();
        if files.is_empty() {
            return Err("Select a file to edit".into());
        }
        // sorted like the files, not in the order picked
        let mut files: Vec<&str> = files.iter().map(AsRef::as_ref).collect();
        files.sort_unstable();
        let paths = self.repository.working_tree_paths(&files)?;
        // from the diff, at the first line of the picked lines or the hunk
        let line = self.pane.selected_lines().map(|lines| *lines.start());
        self.request = Some(Request::External(ExternalRequest::Editor(paths, line)));
        Ok(())
    }

    // The file of the diff the keys on a file act on, while it has the focus: of the hunk
    // selected, else the selected file of a diff without hunks.
    pub fn diff_file(&self) -> Option<Cow<'_, str>> {
        if !self.is_diff_focused() {
            return None;
        }
        self.pane
            .cursor_file()
            .or_else(|| self.selected_file().map(Cow::Borrowed))
    }

    // The files to open in the editor: the picked files, or the selected one; from the diff, its
    // file. A submodule is a directory, not a file to open.
    // Lazily: whether there is one is asked on each draw, see `register_keys`.
    fn editable_files(&self) -> impl Iterator<Item = Cow<'_, str>> {
        let in_diff = self.is_diff_focused();
        let picked = self.picked();
        let selected = (!in_diff && picked.is_empty())
            .then(|| self.selected_row().and_then(FileTreeRow::file_index))
            .flatten()
            .and_then(|i| self.files().get(i));
        let picks = (!in_diff)
            .then(|| self.picked_files())
            .into_iter()
            .flatten();
        let files = selected
            .into_iter()
            .chain(picks)
            .map(|file| Cow::Borrowed(file.path.as_ref()));
        self.diff_file()
            .into_iter()
            .chain(files)
            .filter(|path| !self.repository.is_submodule(path))
    }

    // Whether there is something to commit: staged changes, amending, or an operation to conclude.
    pub fn can_commit(&self) -> bool {
        !self.changes.staged.is_empty()
            || self.draft.amend.is_some()
            || self.repository.operation_in_progress().is_some()
    }

    // The keys of the local changes page, see `Keys`.
    pub fn register_keys(k: &mut Keys<Self>) {
        use UserEvent::*;
        let files = |v: &Self| v.focus() == Focus::Files;
        let diff = |v: &Self| v.is_diff_focused();
        let applies = move |v: &Self| diff(v) && v.pane.applies();
        let commit = |v: &Self| matches!(v.focus(), Focus::Commit(_));
        let conflict = |v: &Self| v.is_conflict_focused();
        let unstaged = |v: &Self| v.section == LocalChangesSection::Unstaged;
        let empty = |v: &Self| v.files().is_empty();
        let picks = |v: &Self| !v.picked().is_empty();
        // a row of the files, or a file, selected
        let row = |v: &Self| v.focus() == Focus::Files && v.selected_row().is_some();
        // a file or directory, not the root row standing for all of them
        let path = |v: &Self| row(v) && !v.selected_row().is_some_and(FileTreeRow::is_root);
        let committable = |v: &Self| v.can_commit();
        let stage = |v: &Self| if unstaged(v) { "stage" } else { "unstage" };
        let what = |v: &Self| v.pane.selected_name();
        // committing, or amending
        let commit_word = |v: &Self| {
            if v.editing_commit() || v.draft.amend.is_some() {
                "amend"
            } else {
                "commit"
            }
            .to_string()
        };

        k.add(
            &[Cancel],
            "clear picks",
            "Back, then clear the picked files, then the filter",
        )
        .when(|v| files(v) && picks(v));
        k.add(
            &[Select],
            "stage",
            "Stage/unstage the file, directory, hunk or line, or the picked files; resolve a conflict",
        )
        .when(row)
        // a conflict resolved by hand is staged, see `select`
        .short(|v| match v.conflict().is_some_and(|c| c.view.sides().is_some()) && !picks(v) {
            true => "resolve".into(),
            false => stage(v).into(),
        });
        k.add(&[Select], "stage", "Stage/unstage the hunk or line")
            .when(applies)
            .short(|v| format!("{} {}", stage(v), what(v)));
        k.add(
            &[Confirm],
            "select hunks",
            "Select the hunks of the diff, then their lines; resolve a conflict",
        )
        .when(|v| files(v) && !empty(v))
        // resolving a conflict, or a submodule's changes, act
        .moves(|v| !(v.conflict().is_some() && !picks(v)) && !v.shows_submodule())
        .short(|v| {
            let resolve = v.conflict().is_some() && !picks(v);
            match (resolve, v.shows_submodule()) {
                (true, _) => "resolve",
                (false, true) => "submodule",
                (false, false) => "select hunks",
            }
            .into()
        });
        k.add(
            &[Confirm],
            "unstaged",
            "On the empty staged files, go to the unstaged ones",
        )
        .when(|v| files(v) && empty(v) && !unstaged(v))
        .moves(|_| true);
        register_diff_keys(
            k,
            |v| v.is_diff_focused().then_some(&v.pane),
            |v| v.ctx.diff_options.get().context,
        );
        k.add(
            &[Select],
            "choose",
            "Choose the side or the tool of the conflict",
        )
        .when(conflict);
        k.add(
            &[ToggleSelect],
            "select",
            "Select the files from the first to the selected one",
        )
        .when(row)
        .short(|v| {
            if v.is_visual() {
                "end select"
            } else {
                "select"
            }
            .into()
        });
        k.add(
            &[Discard],
            "discard",
            "Discard the unstaged file, directory, hunk or line",
        )
        // `git restore` leaves a submodule's checkout as it is
        .when(move |v| (row(v) || applies(v)) && unstaged(v) && !v.shows_submodule());
        // on the empty unstaged files enter commits too, see `enter`; with nothing to commit they
        // say so, unlisted
        let commits = move |v: &Self| commit(v) || (files(v) && empty(v) && unstaged(v));
        const COMMIT: &str =
            "Commit after confirming (finishing a merge, cherry-pick or revert, or going on with a rebase)";
        let availability = move |applies: bool, v: &Self| match (applies, committable(v)) {
            (false, _) => Availability::Off,
            (true, false) => Availability::Warns,
            (true, true) => Availability::Works,
        };
        k.add_where(&[Confirm], "commit", COMMIT, move |v| {
            availability(commits(v), v)
        })
        .short(commit_word);
        let not_typing = |v: &Self| !v.is_editing();
        k.add_where(&[Commit], "commit", COMMIT, move |v| {
            availability(not_typing(v), v)
        })
        .short(commit_word);
        k.add(&[Continue], "continue", "Continue the rebase in progress")
            .when(|v| v.continuing_operation().is_some());
        k.add(
            &[Abort],
            "abort",
            "Abort the rebase, merge, cherry-pick or revert in progress, after confirming",
        )
        .when(|v| v.repository.operation_in_progress().is_some());
        k.add(
            &[Skip],
            "skip",
            "Skip the commit the rebase, cherry-pick or revert stopped at, after confirming",
        )
        .when(|v| v.skippable_operation().is_some());
        k.add(
            &[ToggleAmend],
            "amend",
            "Amend the last commit, or stop amending",
        )
        .when(|v| v.can_toggle_amend())
        .short(|v| {
            if v.draft.amend.is_some() {
                "stop amending"
            } else {
                "amend"
            }
            .into()
        });
        k.add(
            &[Select, Edit],
            "type",
            "Type the message, in the commit section",
        )
        .when(commit);
        k.add(
            &[Stash],
            "stash",
            "Stash the files checked in a popup, the picked ones or else all",
        )
        .when(|v| files(v) && v.count() > 0);
        k.add(
            &[Edit],
            "edit",
            "Open the picked files, or the selected one, in $VISUAL or $EDITOR; from the diff, its file at the selected lines",
        )
        .when(move |v| (files(v) || diff(v)) && v.editable_files().next().is_some());
        k.add(
            &[Blame],
            "blame",
            "Blame the selected file as of the last commit",
        )
        .when(move |v| (files(v) || diff(v)) && v.single_target_file().is_some());
        k.add(
            &[Timeline],
            "timeline",
            "Show the commits changing the selected file, or the files of the folder",
        )
        .when(move |v| (files(v) || diff(v)) && v.timeline_path().is_some());
        k.add(&[Search], "filter", "Filter the files")
            .when(|v| files(v) && !empty(v));
        k.add(&[Search], "search", "Search the diff").when(diff);
        k.add(
            &[ShortCopy],
            "copy path",
            "Copy the paths of the picked files, or of the selected one, from the top of the repository",
        )
        .when(row);
        k.add(
            &[FullCopy],
            "copy full path",
            "Copy the absolute paths of the picked files, or of the selected one",
        )
        .when(row);
        // in the working tree, without a link
        crate::view::register_file_text_keys(k, move |v| v.diff_file().is_some(), |_| false);
        k.add(
            &[Ignore],
            "ignore",
            "Add the picked files and directories, or the selected one, to .gitignore",
        )
        // the picks, wherever the cursor is, like on the root row
        .when(move |v| path(v) || (files(v) && !v.picked().is_empty()));
        k.add(
            &[Cancel],
            "back",
            "Back to the files, from the diff, the conflict or the commit section",
        )
        .when(|v| diff(v) || conflict(v) || commit(v));
        k.quiet(
            &[Cancel],
            "Back, then clear the picked files, then the filter",
        )
        .when(|v| files(v) && !picks(v));
        k.quiet(&[GoToNext, GoToPrevious], "Go to the next/previous match")
            .when(diff);
        k.quiet(&[NextFile], "Next file, staying in the diff")
            .when(|v| files(v) || diff(v));
        k.quiet(&[PreviousFile], "Previous file, staying in the diff")
            .when(|v| files(v) || diff(v));
        k.quiet(
            &[NextFolder],
            "Next folder at the same depth (or a level up), staying in the diff",
        )
        .when(|v| files(v) || diff(v));
        k.quiet(
            &[PreviousFolder],
            "Previous folder at the same depth (or a level up), staying in the diff",
        )
        .when(|v| files(v) || diff(v));
        k.quiet(
            &[NavigateDown, SelectDown, NavigateUp, SelectUp],
            "Select the next/previous file, hunk, line, conflict choice or message box",
        );
        k.quiet(
            &[GoToTop, GoToBottom],
            "Select the first/last file, hunk or line, or the summary/description",
        )
        .when(|v| files(v) || diff(v) || commit(v));
        k.quiet(
            &[NavigateRight, NavigateLeft],
            "Expand/collapse the directory; choose a side of the conflict",
        )
        .when(|v| files(v) || conflict(v));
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
            "Scroll the focused panel; from the files, move a page or a line at a time",
        );
        k.quiet(
            &[FocusPanel(1), FocusPanel(2), FocusPanel(3)],
            "Focus the unstaged files, the staged files, the commit message",
        );
        if k.view().is_none() {
            Self::register_typing_message(k);
        }
    }

    // The keys of what has the focus, for the status bar; not the ones moving around.
    pub fn keys(&self) -> KeyList {
        if self.is_typing_query() {
            return crate::widget::tree_query::typing_keys(
                self.ctx.search_options.get(),
                self.query_kind(),
            );
        }
        let mut keys = Keys::of(self);
        if self.is_editing() {
            // every other key is typed
            Self::register_typing_message(&mut keys);
        } else {
            Self::register_keys(&mut keys);
        }
        keys.list()
    }

    fn register_typing_message(k: &mut Keys<Self>) {
        k.add(
            &[UserEvent::Cancel],
            "stop typing",
            "Stop typing the message",
        );
    }

    pub fn repository(&self) -> &'a Repository {
        self.repository
    }

    // Adds the picked files and directories, or the selected one, to .gitignore; returns what to
    // tell.
    pub fn ignore_selected(&mut self) -> Result<String, String> {
        let entries = self.picked().entries(self.tree());
        if entries.is_empty() {
            return Ok(String::new());
        }
        let result = self.repository.ignore_entries(&entries);
        self.reload();
        result
    }

    pub fn toplevel(&self) -> &std::path::Path {
        self.repository.path()
    }

    #[cfg(test)]
    fn take_external_request(&mut self) -> Option<ExternalRequest> {
        match self.request.take() {
            Some(Request::External(request)) => Some(request),
            other => std::mem::replace(&mut self.request, other).and(None),
        }
    }

    // Goes one level deeper: files -> hunks -> lines of the selected hunk.
    // Does nothing when the diff has no hunk to select.
    // In the commit section, starts editing the message; on a conflicted file, goes into its
    // conflict panel, whose choice space runs, see `select`.
    pub fn enter(&mut self) -> Result<(), String> {
        match self.focus() {
            Focus::Commit(_) | Focus::Typing(_) => self.commit()?,
            Focus::Side => {
                self.pane.enter();
            }
            Focus::Submodule => {}
            // the submodule panel is read on its own, like the diff
            Focus::Files if self.shows_submodule() => self.chosen = Focus::Submodule,
            Focus::Files if self.picked().is_empty() && self.conflict().is_some() => {
                // a conflicted file is resolved from the conflict panel instead of its diff
                if let Some(conflict) = self.conflict_mut() {
                    conflict.set_item(ConflictItem::first(&conflict.view));
                }
                self.chosen = Focus::Side;
            }
            // nothing here to open: on from the unstaged files to committing, from the staged
            // ones back to the unstaged, as nothing staged commits nothing
            Focus::Files if self.files().is_empty() => match self.section {
                LocalChangesSection::Unstaged => {
                    self.focus_commit();
                    self.commit()?;
                }
                LocalChangesSection::Staged => self.focus_section(LocalChangesSection::Unstaged),
            },
            Focus::Files => {
                if !self.pane.enter() && self.pane.diff().is_some_and(|diff| diff.converted) {
                    return Err(CONVERTED_DIFF.into());
                }
            }
        }
        Ok(())
    }

    // Goes one level back: lines -> hunks -> files, or from the commit section or the conflict
    // panel to the files. Returns false when already at the files.
    pub fn back(&mut self) -> bool {
        match self.focus() {
            Focus::Typing(field) => self.chosen = Focus::Commit(field),
            Focus::Commit(_) => self.chosen = Focus::Files,
            Focus::Side if self.conflict().is_some() => self.chosen = Focus::Files,
            Focus::Submodule => self.chosen = Focus::Files,
            Focus::Side if self.pane.is_selecting_lines() => {
                self.pane.back();
            }
            Focus::Side => self.focus_files(),
            Focus::Files => return false,
        }
        true
    }

    // Moves the focus to the panel that way: the files are on the left, unstaged over staged, the
    // diff (or conflict panel) on the right over the commit message. Returns false when there is
    // none, or nothing to focus in it, like a diff without hunks.
    pub fn move_focus(&mut self, direction: Direction) -> Result<bool, String> {
        use LocalChangesSection::*;
        match (self.focus(), direction) {
            (Focus::Files, Direction::Down) if self.section == Unstaged => {
                self.focus_section(Staged)
            }
            (Focus::Files, Direction::Up) if self.section == Staged => self.focus_section(Unstaged),
            // a focus key only moves the focus: with no files, on to the message without committing
            (Focus::Files, Direction::Right) if self.files().is_empty() => self.focus_commit(),
            (Focus::Files, Direction::Right) => {
                self.enter()?;
                return Ok(self.focus() != Focus::Files);
            }
            (Focus::Side | Focus::Submodule, Direction::Down) => self.focus_commit(),
            (
                Focus::Submodule | Focus::Side | Focus::Commit(_) | Focus::Typing(_),
                Direction::Left,
            ) => self.focus_files(),
            // into the diff of the selected file, else its files
            (Focus::Commit(_) | Focus::Typing(_), Direction::Up) => {
                self.focus_files();
                if !self.files().is_empty() {
                    self.enter()?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    // Clears the files and the lines picked but in the panel of `target`, see
    // `App::clear_picks_off`.
    pub fn clear_picks_off(&mut self, target: Option<Target>) {
        let panels = [Target::Unstaged, Target::Staged];
        for (section, panel) in self.sections.iter_mut().zip(panels) {
            if target != Some(panel) {
                section.picked.clear(&mut section.tree);
            }
        }
        if target != Some(Target::ChangesSide) {
            self.pane.clear_picks();
        }
    }

    // Focuses the panel the mouse points at and selects its row there, see `View::point`; false
    // for what isn't on the page.
    pub fn point(&mut self, target: Target, row: Option<usize>, picks: OnPicks) -> bool {
        match target {
            Target::Unstaged | Target::Staged => {
                let section = match target {
                    Target::Unstaged => LocalChangesSection::Unstaged,
                    _ => LocalChangesSection::Staged,
                };
                self.focus_section(section);
                let current = self.current_mut();
                current.picked.prepare_point(&mut current.tree, row, picks);
                if let Some(row) = row {
                    self.update_tree(|tree| tree.select_index(row));
                }
            }
            // from the commit message too
            Target::ChangesSide => {
                self.chosen = Focus::Side;
                self.pane.point(row, picks);
            }
            Target::Conflict(item) => {
                if let Some(conflict) = self.conflict_mut() {
                    conflict.set_item(item);
                    self.chosen = Focus::Side;
                }
            }
            Target::Commit(field) => {
                self.focus_files();
                self.chosen = Focus::Commit(field);
            }
            Target::Submodule => {
                if self.shows_submodule() {
                    self.chosen = Focus::Submodule;
                }
            }
            _ => return false,
        }
        true
    }

    // Whether the files or the lines of the diff are being picked from where a visual selection
    // started.
    pub fn is_picking(&self) -> bool {
        match self.is_diff_focused() {
            true => self.pane.is_visual(),
            false => self.focus() == Focus::Files && self.is_visual(),
        }
    }

    // Moves the focus to the files, whose diff shows the row under the cursor again.
    pub fn focus_files(&mut self) {
        self.chosen = Focus::Files;
        self.pane.leave();
    }

    // Moves the cursor of the files by every key scrolling the list; returns whether the cursor
    // moved.
    pub fn navigate_files(&mut self, event: UserEvent) -> bool {
        let before = self.cursor();
        self.tree_mut().navigate(event);
        let moved = self.cursor() != before;
        if moved {
            self.diff_stale = true;
            self.sync_visual_picks();
        }
        moved
    }

    // Moves the selected line or hunk, the commit of the submodule or the field of the message,
    // else the cursor of the files.
    pub fn step(&mut self, step: Step) {
        match self.focus() {
            Focus::Side if self.conflict().is_none() => self.pane.step(step),
            Focus::Submodule => {
                if let Some(submodule) = self.submodule_mut() {
                    submodule.step(step);
                }
            }
            // the summary, or the description under it
            Focus::Commit(_) | Focus::Typing(_) => {
                let field = match step {
                    Step::Next | Step::Last => CommitField::Description,
                    _ => CommitField::Summary,
                };
                self.chosen = match self.focus() {
                    Focus::Typing(_) => Focus::Typing(field),
                    _ => Focus::Commit(field),
                };
            }
            _ => {
                let row = match step {
                    Step::Next => self.cursor() + 1,
                    Step::Prev => self.cursor().saturating_sub(1),
                    Step::First => 0,
                    Step::Last => usize::MAX,
                };
                self.move_cursor(row);
            }
        }
    }

    // Scrolls what has the focus by every key scrolling it: the files or the submodule move, the
    // commit message scrolls, and the diff or the conflict sides scroll. Returns whether `event`
    // was one of them.
    pub fn scroll(&mut self, event: UserEvent) -> bool {
        match self.focus() {
            Focus::Files => self.navigate_files(event),
            Focus::Submodule => self
                .submodule_mut()
                .is_some_and(|submodule| submodule.navigate(event)),
            Focus::Commit(field) => self.draft.field_mut(field).scroll(event),
            Focus::Side => self.pane.scroll(event),
            Focus::Typing(_) => false,
        }
    }

    // Prepares the graph images of the submodule panel, if one is shown, see `CommitListState`.
    pub fn prepare_graph_uploads(&mut self) {
        if let Some(submodule) = self.submodule_mut() {
            submodule.ensure_visible_graph_uploaded();
        }
    }

    // Tells the submodule panel the height its list is drawn in, before its graph images are
    // prepared: only the rows shown are drawn, not every commit in the range.
    pub fn update_submodule_height(&mut self, area: Rect) {
        if self.submodule().is_none() {
            return;
        }
        let diff = local_changes_areas(&self.ctx, area, self).diff;
        if let Some(submodule) = self.submodule_mut() {
            // the panel's borders and the note line
            submodule.set_list_height(diff.height.saturating_sub(3) as usize);
        }
    }

    // The graph images the submodule panel has queued, to write to the terminal.
    pub fn drain_pending_graph_uploads(&mut self) -> Vec<String> {
        self.submodule_mut()
            .map_or_else(Vec::new, SubmodulePanel::drain_pending_graph_uploads)
    }

    // Staging the unstaged changes, unstaging the staged ones.
    fn patch_direction(&self) -> PatchDirection {
        match self.section {
            LocalChangesSection::Unstaged => PatchDirection::Forward,
            LocalChangesSection::Staged => PatchDirection::Reverse,
        }
    }

    // Space: stages the selected line, hunk, file or directory, or unstages it in the staged
    // section; runs the choice of the conflict panel; types in the commit section.
    // The files reload after a change, even on failure, since git may have changed part of the
    // index, see `change_files`.
    pub fn select(&mut self) -> Result<(), String> {
        match self.focus() {
            Focus::Commit(_) | Focus::Typing(_) => {
                self.edit_message();
                Ok(())
            }
            Focus::Side if let Some(conflict) = self.conflict() => {
                self.activate_conflict_item(conflict.item())
            }
            // the submodule panel is read-only
            Focus::Submodule => Ok(()),
            Focus::Side => {
                // the patch is made and applied the same way
                let direction = self.patch_direction();
                if let Some(patch) = self.pane.selected_patch(direction) {
                    let apply = move |tree: &WorkTree| tree.apply_patch(&patch, direction);
                    self.change_files(apply, AfterChange::Nothing);
                }
                Ok(())
            }
            // like lazygit, a conflicted file is never staged with its markers: it is resolved in
            // the conflict panel, and staged once resolved by hand, see `toggle_stage_row`
            Focus::Files
                if self.picked().is_empty()
                    && self.conflict().is_some_and(|c| c.view.sides().is_some()) =>
            {
                self.enter()
            }
            // the picks cleared once staged, see `AfterChange`
            Focus::Files => {
                self.toggle_stage_row();
                Ok(())
            }
        }
    }

    // Stages the selected or picked files, or unstages them in the staged section, see
    // `change_files`.
    fn toggle_stage_row(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        // with picked rows or a filter, the files are given rather than the whole directory
        let targets = self.target_files();
        let mut paths = if self.picked().is_empty() && self.tree().filter().is_none() {
            vec![row.path.as_ref()]
        } else {
            file_paths(&targets)
        };
        if paths.is_empty() {
            return;
        }
        // a rename is only fully (un)staged together with its source path
        paths.extend(targets.iter().filter_map(|f| f.orig_path.as_deref()));
        let paths: Vec<String> = paths.into_iter().map(String::from).collect();
        let staged_base = self.draft.amend_base().map(String::from);
        let section = self.section;
        let change = move |tree: &WorkTree| {
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            match section {
                // staged only once each conflict under them, as git has them then, is resolved by
                // hand: checked when staging, never on a reload, which would take the index's lock
                // in the background, see `hand_resolved`
                LocalChangesSection::Unstaged => {
                    tree.check_resolved(&paths)?;
                    tree.stage_paths(&paths)
                }
                LocalChangesSection::Staged => tree.unstage_paths(&paths, staged_base.as_deref()),
            }
        };
        self.change_files(change, AfterChange::ClearPicks(section));
    }

    // Reloads with `files`, loaded in the background, for changes made outside the app, leaving the
    // page as it is (scroll, focus) when nothing it shows changed.
    // Those from before its own last change are dropped, and wait for one loading after a change.
    pub fn reload_if_changed(&mut self, files: FilesSnapshot) -> bool {
        let stale = files.started < self.reloaded || self.files_loading.is_some();
        let changed = !stale && files.stamp != self.files_stamp;
        match changed {
            true if self.needs_reload() => self.reload(),
            true => {
                self.show_files(ReloadedFiles {
                    result: Ok(()),
                    files: Some(files),
                    after: AfterChange::Nothing,
                });
            }
            false => {}
        }
        changed
    }

    // Whether files loaded without the page, like by the refresher, aren't shown as they are but
    // loaded again: while amending, the staged section shows the last commit too, see
    // `change_files`.
    fn needs_reload(&self) -> bool {
        self.draft.amend.is_some()
    }

    // Reloads the changes, keeping each section's selection on the same path if it still exists,
    // otherwise on the same position, like lazygit does after staging, see `change_files`.
    pub fn reload(&mut self) {
        self.change_files(|_| Ok(()), AfterChange::Nothing);
    }

    // Makes `change` to the files (staging, unstaging) and loads them again, then does `after` if it
    // succeeded: on another thread, the screen keeping up meanwhile, its error shown once done, see
    // `show_files`.
    fn change_files(
        &mut self,
        change: impl FnOnce(&WorkTree) -> Result<(), String> + Send + 'static,
        after: AfterChange,
    ) {
        self.reloaded = Instant::now();
        let work_tree = self.repository.work_tree();
        // while amending, the staged section shows the last commit too, see `Amend`
        let amend_base = self.draft.amend_base().map(String::from);
        let work = move || {
            let result = change(&work_tree);
            let files = work_tree.load_files().map(|files| match amend_base {
                Some(base) => files.with_staged(work_tree.staged_changes_against(&base)),
                None => files,
            });
            match files {
                Ok(files) => ReloadedFiles {
                    result,
                    files: Some(files),
                    after,
                },
                Err(err) => ReloadedFiles {
                    result: result.and(Err(err)),
                    files: None,
                    after,
                },
            }
        };
        self.files_loading = Some(Job::command(self.tx.clone(), work));
    }

    // The picks with no changes left, discarded or stashed, go: those that are no file nor
    // directory of one.
    fn drop_gone_picks(&mut self) {
        let files = [&self.changes.unstaged, &self.changes.staged];
        for (section, files) in self.sections.iter_mut().zip(files) {
            // with none, there is nothing to look for
            if section.picked.is_empty() {
                continue;
            }
            // each file, its directories and the root while there is one
            let kept: FxHashSet<&str> = files
                .iter()
                .flat_map(|f| ancestors(&f.path).chain([f.path.as_str()]))
                .collect();
            section.picked.retain(|p| kept.contains(p));
        }
    }

    // Shows `reloaded`, the files loaded after a change, and the change's error.
    fn show_files(&mut self, reloaded: ReloadedFiles) {
        let ReloadedFiles {
            result,
            files,
            after,
        } = reloaded;
        let changed = result.is_ok();
        if let Err(err) = result {
            self.tx.send(AppEvent::NotifyError(err));
        }
        let Some(FilesSnapshot {
            changes,
            count,
            trees,
            stamp,
            ..
        }) = files
        else {
            return;
        };
        let selected_path = self.selected_path();
        self.files_stamp = stamp;
        self.changes = changes;
        self.change_count = count;
        self.prepare_message();
        self.sync_amend();
        self.offer_resolved_commit();
        for (section, tree) in self.sections.iter_mut().zip(trees) {
            // a visual selection goes on from its start, see `FileTreeState::rebuild_rows_keeping`
            section.tree.set_tree(tree);
            section.counts.outdate();
        }
        self.drop_gone_picks();
        if let (true, AfterChange::ClearPicks(section)) = (changed, after) {
            let section = &mut self.sections[section as usize];
            section.picked.clear(&mut section.tree);
        }

        let in_diff = self.is_diff_focused();
        let selection = self.pane.selection();
        let (chosen, item) = (self.chosen, self.conflict().map(|c| c.item()));
        self.load_diff();
        let same = self.selected_path() == selected_path;
        // stay in the diff while the same path still has hunks left
        if in_diff && same && self.conflict().is_none() {
            self.pane.restore(selection);
        }
        // and in the conflict or submodule panel of the same path, as it was
        match (chosen, item, &mut self.beside) {
            // checked against what it shows now, see `ConflictPanel::set_item`
            (Focus::Side, Some(item), Beside::Conflict(conflict)) if same => {
                conflict.set_item(item);
                self.chosen = chosen;
            }
            (Focus::Side, Some(item), Beside::ConflictLoading(_, shown)) if same => {
                *shown = item;
                self.chosen = chosen;
            }
            (Focus::Submodule, _, Beside::Submodule(_) | Beside::SubmoduleReading(_)) if same => {
                self.chosen = chosen;
            }
            _ => {}
        }
    }

    // Before drawing: the lines changed in the files of both sections.
    pub fn load_counts(&mut self) {
        let whitespace = self.ctx.diff_options.get().whitespace;
        let base = self.draft.amend_base();
        let of = [DiffOf::Unstaged, DiffOf::Staged { base }];
        for (section, of) in self.sections.iter_mut().zip(of) {
            section.counts.load_in_background(&self.tx, whitespace, || {
                self.repository.local_line_counts_work(of, whitespace)
            });
        }
    }

    #[cfg(test)]
    pub fn is_counting(&self) -> bool {
        self.sections.iter().any(|s| s.counts.is_loading())
    }

    // The files of the current section in `row`, which pass the filter.
    fn row_files(&self, row: &FileTreeRow) -> Vec<&LocalChangeFile> {
        self.files()
            .iter()
            .filter(|f| row.contains(&f.path) && self.tree().keeps(&f.path))
            .collect()
    }

    // Starts typing a search of the diff while it has the focus, going from its selected row, else
    // a filter of the files, moving the focus back to them.
    pub fn start_query(&mut self) {
        if self.is_diff_focused() {
            let from = self.pane.selected_row();
            self.diff_query.start_search(from);
            return;
        }
        self.focus_section(self.section);
        self.tree_mut().cancel_visual();
        // a filter goes from no row, see `TreeQuery::step_from`
        let section = self.current_mut();
        section.query.start_filter(section.tree.filter());
    }

    pub fn is_typing_query(&self) -> bool {
        self.query().is_editing() || self.diff_query.is_editing()
    }

    // The search of the diff while it has the focus, else that of the focused section.
    pub fn active_query(&self) -> &TreeQuery {
        if self.is_diff_focused() {
            &self.diff_query
        } else {
            self.query()
        }
    }

    // How the search of the diff went, while it has the focus; the files are only filtered.
    pub fn search_outcome(&self) -> Option<SearchOutcome> {
        let query = self
            .diff_query
            .search()
            .filter(|_| self.is_diff_focused())?;
        self.pane
            .search_outcome(query, self.ctx.search_options.get())
    }

    // The diff is searched as text, the files by name.
    pub fn query_kind(&self) -> SearchKind {
        if self.is_diff_focused() {
            SearchKind::Text
        } else {
            SearchKind::Names
        }
    }

    // Types `key` in the query being typed, see `type_query`: the search of the diff, else the
    // search or the filter of the files.
    pub fn type_query_key(&mut self, key: KeyEvent) {
        let ctx = self.ctx.clone();
        let kind = self.query_kind();
        if self.diff_query.is_editing() {
            if type_query(&ctx, &mut self.diff_query, key, kind) == Some(QueryKind::Search) {
                self.search_diff(SearchDirection::Current, ctx.search_options.get());
            }
            return;
        }
        let change = type_query(&ctx, self.query_mut(), key, kind);
        self.apply_query_change(change, ctx.search_options.get());
    }

    // Clears the filter of the files, the only query they have, see `start_query`. Returns false
    // when there was none.
    pub fn clear_query(&mut self, options: SearchOptions) -> bool {
        let filtered = self.tree().filter().is_some();
        if filtered {
            self.update_tree(|tree| tree.set_filter(None, options));
        }
        filtered
    }

    // Clears the search of the diff while it has the focus. Returns false when there was none.
    pub fn clear_diff_query(&mut self) -> bool {
        self.is_diff_focused() && self.diff_query.clear()
    }

    // Returns false when the search matched nothing, see `active_query`.
    pub fn search_next(&mut self, toward: Toward, options: SearchOptions) -> bool {
        !self.is_diff_focused() || self.search_diff(SearchDirection::from(toward), options)
    }

    // Selects the match of the diff search: the changed line it is on, else its hunk. Returns
    // false when there is none.
    fn search_diff(&mut self, direction: SearchDirection, options: SearchOptions) -> bool {
        let Some(query) = self.diff_query.search().map(String::from) else {
            return true;
        };
        let from = self.diff_query.step_from(self.pane.selected_row());
        self.pane.search(&query, from, direction, options)
    }

    // The selected line as in the file, or the selected hunk as a diff, to copy.
    pub fn selected_diff_text(&self) -> Option<String> {
        self.pane.selected_text().filter(|_| self.is_diff_focused())
    }

    // The files are only filtered, see `start_query`.
    fn apply_query_change(&mut self, change: Option<QueryKind>, options: SearchOptions) {
        if change == Some(QueryKind::Filter) {
            // only the focused section is filtered
            let filter = self.query().typed_filter().map(String::from);
            let before = self.selected_path();
            self.update_tree(|tree| tree.set_filter(filter.as_deref(), options));
            // the same folder or root row shows other files: its diff, of them, loads again once
            // typing settles, rather than for each key; a file's own diff stays the same
            let folder = self
                .tree()
                .selected()
                .is_some_and(|row| row.is_root() || row.is_dir());
            if folder && self.selected_path() == before {
                self.diff_due =
                    Some((self.ctx.now)() + crate::widget::commit_list::SEARCH_SETTLES_AFTER);
            }
        }
    }

    // Goes to the next file of the section, skipping directories; from its diff, on in the diff of
    // the next file.
    pub fn select_next_file(&mut self, toward: Toward) -> Result<(), String> {
        let in_diff = self.is_diff_focused();
        if !(in_diff || self.focus() == Focus::Files) {
            return Ok(());
        }
        let rows = self.tree().all_rows();
        let selected = self
            .selected_path()
            .and_then(|path| rows.iter().position(|row| *row.path == *path));
        // the root row, above every row: the first file is the next, the last the previous
        let (current, direction) = match (selected, toward) {
            (Some(selected), _) => (selected, SearchDirection::from(toward)),
            (None, Toward::Next) => (0, SearchDirection::Current),
            (None, Toward::Previous) => (0, SearchDirection::Previous),
        };
        let path = find_next(&rows, current, direction, |row| !row.is_dir());
        self.chosen = Focus::Files;
        self.update_tree(|tree| tree.reveal(path.as_deref()));
        if in_diff {
            self.enter()?;
        }
        Ok(())
    }

    // Goes to the next folder at the depth of the selected one (of the selected file's), or a level
    // up when none is left at it, round; closed folders stay closed. From the diff, on in the diff
    // of the first file of that folder.
    pub fn select_next_folder(&mut self, toward: Toward) -> Result<(), String> {
        let in_diff = self.is_diff_focused();
        if !(in_diff || self.focus() == Focus::Files) {
            return Ok(());
        }
        let rows = self.tree().all_rows();
        let selected = self
            .selected_path()
            .and_then(|path| rows.iter().position(|row| *row.path == *path));
        let folder = match selected {
            // the root row, above everything: the first or the last folder at the top
            None => {
                let mut top = rows.iter().filter(|row| row.is_dir() && row.depth == 0);
                match toward {
                    Toward::Next => top.next(),
                    Toward::Previous => top.next_back(),
                }
                .map(|row| row.path.to_string())
            }
            Some(selected) => {
                // a file goes from its folder; a file at the top from itself
                let from = (0..=selected)
                    .rev()
                    .find(|&i| rows[i].is_dir() && rows[i].contains(&rows[selected].path))
                    .unwrap_or(selected);
                let anchor = &rows[from];
                find_next(&rows, from, SearchDirection::from(toward), |row| {
                    row.is_dir() && row.depth <= anchor.depth && !anchor.contains(&row.path)
                })
            }
        };
        let Some(folder) = folder else {
            return Ok(());
        };
        let target = match in_diff {
            true => rows
                .iter()
                .find(|row| !row.is_dir() && path_contains(&folder, &row.path))
                .map_or(folder, |file| file.path.to_string()),
            false => folder,
        };
        self.chosen = Focus::Files;
        self.update_tree(|tree| tree.reveal(Some(&target)));
        if in_diff {
            self.enter()?;
        }
        Ok(())
    }

    // Applies a tree operation, reloading the diff when the selection changed.
    fn update_tree<R>(&mut self, f: impl FnOnce(&mut FileTreeState) -> R) -> R {
        let before = self.selected_path();
        let result = f(self.tree_mut());
        self.sync_visual_picks();
        if self.selected_path() != before || self.pane.diff().is_none_or(|d| d.raw.is_empty()) {
            self.load_diff();
        }
        result
    }

    pub fn expand(&mut self) {
        if self.is_files_focused() {
            self.update_tree(FileTreeState::expand);
        }
    }

    // Shows the files of the focused section in their folders, or as a list.
    pub fn toggle_tree_view(&mut self) {
        if self.is_files_focused() {
            self.update_tree(FileTreeState::toggle_view);
        }
    }

    // Collapses the selected directory, or moves to the parent directory when it is not open.
    pub fn collapse(&mut self) {
        if self.is_files_focused() {
            self.update_tree(FileTreeState::collapse);
        }
    }

    pub fn focused_panel(&self) -> ZoomPanel {
        match (self.focus(), self.section) {
            (Focus::Files, LocalChangesSection::Unstaged) => ZoomPanel::Unstaged,
            (Focus::Files, LocalChangesSection::Staged) => ZoomPanel::Staged,
            (Focus::Submodule | Focus::Side, _) => ZoomPanel::ChangesSide,
            (Focus::Commit(_) | Focus::Typing(_), _) => ZoomPanel::Commit,
        }
    }

    pub fn is_files_focused(&self) -> bool {
        self.focus() == Focus::Files
    }

    fn current(&self) -> &Section {
        self.section_state(self.section)
    }

    fn current_mut(&mut self) -> &mut Section {
        &mut self.sections[self.section as usize]
    }

    fn section_state(&self, section: LocalChangesSection) -> &Section {
        &self.sections[section as usize]
    }

    fn tree(&self) -> &FileTreeState {
        &self.current().tree
    }

    fn tree_mut(&mut self) -> &mut FileTreeState {
        &mut self.current_mut().tree
    }

    // The search and filter of the focused section.
    fn query(&self) -> &TreeQuery {
        &self.current().query
    }

    fn query_mut(&mut self) -> &mut TreeQuery {
        &mut self.current_mut().query
    }

    fn query_of(&self, section: LocalChangesSection) -> &TreeQuery {
        &self.section_state(section).query
    }

    #[cfg(test)]
    pub fn rows(&self) -> &[FileTreeRow] {
        self.tree().rows()
    }

    fn files(&self) -> &[LocalChangeFile] {
        match self.section {
            LocalChangesSection::Unstaged => &self.changes.unstaged,
            LocalChangesSection::Staged => &self.changes.staged,
        }
    }

    fn cursor(&self) -> usize {
        self.tree().cursor()
    }

    // Moves the cursor in the files; the diff of the row loads once used, see `load_stale_diff`.
    fn move_cursor(&mut self, cursor: usize) {
        let before = self.cursor();
        self.tree_mut().select_index(cursor);
        if self.cursor() != before {
            self.diff_stale = true;
            self.sync_visual_picks();
        }
    }

    // What `event` acts on, so what it waits for while that loads: what is beside the files for
    // the keys on it, moving through it too, going into it (enter, ctrl-l) or resolving the
    // conflict shown there (space); else the files, but for moving through them, which reload in
    // place, and typing into the message or the filter of the files.
    pub fn needs(&self, event: UserEvent) -> Needs {
        use UserEvent::*;
        let beside = match self.focus() {
            Focus::Side | Focus::Submodule => true,
            Focus::Commit(_) | Focus::Typing(_) => false,
            Focus::Files => {
                matches!(event, Confirm | FocusRight)
                    || (event == Select && self.selected_conflict().is_some())
            }
        };
        match event {
            _ if beside => Needs::Beside,
            _ if event.moves_selection() => Needs::Nothing,
            Unknown => Needs::Nothing,
            _ => Needs::Files,
        }
    }

    // When the diff of the selected folder loads again once typing a filter settles, see
    // `apply_query_change`.
    pub fn diff_due(&self) -> Option<Instant> {
        self.diff_due
    }

    // Whether the files load again, after a change made on another thread, see `change_files`.
    pub fn is_files_loading(&self) -> bool {
        self.files_loading.is_some()
    }

    // Waits for the files reloading; what is beside the row the cursor moved to starts loading,
    // so the keys know what it is (a conflict, a submodule).
    fn load_stale_files(&mut self) {
        if let Some(job) = self.files_loading.take() {
            self.show_files(job.wait());
        }
        // a key acting on the diff doesn't wait for typing to settle
        if std::mem::take(&mut self.diff_stale) | self.diff_due.take().is_some() {
            self.load_diff();
        }
    }

    // Loads the diff of the selected row, when the cursor moved since it was, or waits for the
    // one loading in the background: before a key acts on it.
    pub fn load_stale_diff(&mut self) {
        self.load_stale_files();
        self.wait_conflict();
        match std::mem::replace(&mut self.beside, Beside::Diff) {
            Beside::SubmoduleReading(job) => self.show_submodule_read(job.wait()),
            beside => self.beside = beside,
        }
        self.pane.wait_loading();
        if let Beside::Submodule(submodule) = &mut self.beside {
            submodule.wait(&self.ctx);
        }
    }

    // Whether the files, the diff, the conflict or the submodule beside them load in the
    // background.
    #[cfg(test)]
    pub fn is_diff_loading(&self) -> bool {
        self.files_loading.is_some() || self.is_beside_loading()
    }

    // Whether the diff, the conflict or the submodule beside the files loads in the background.
    fn is_beside_loading(&self) -> bool {
        let submodule = self
            .submodule()
            .and_then(SubmodulePanel::loading_since)
            .is_some();
        let reading = matches!(
            self.beside,
            Beside::ConflictLoading(..) | Beside::SubmoduleReading(_)
        );
        self.pane.loading_since().is_some() || submodule || reading
    }

    // Before drawing: starts loading the diff of the row the cursor moved to on another thread,
    // the screen keeping up with the keys meanwhile, or shows it once loaded.
    pub fn load_stale_diff_in_background(&mut self) {
        if let Some(loaded) = self.files_loading.as_ref().and_then(Job::try_take) {
            self.files_loading = None;
            self.show_files(loaded);
        }
        if self.diff_due.is_some_and(|due| (self.ctx.now)() >= due) {
            self.diff_due = None;
            self.diff_stale = true;
        }
        if self.diff_stale {
            self.load_diff();
        }
        self.poll_conflict();
        let read = match &self.beside {
            Beside::SubmoduleReading(job) => job.try_take(),
            _ => None,
        };
        if let Some(read) = read {
            self.show_submodule_read(read);
        }
        self.pane.poll_loading();
        if let Beside::Submodule(submodule) = &mut self.beside {
            submodule.poll(&self.ctx);
        }
    }

    pub fn selected_row(&self) -> Option<&FileTreeRow> {
        self.tree().selected()
    }

    // The warning of the selected row of a file and a folder of one path, see `replaced_note`.
    fn replaced_note(&self) -> Option<String> {
        let crate::path_tree::RowKind::Replaced(file) = self.selected_row()?.kind else {
            return None;
        };
        Some(replaced_note(self.files()[file].status.symbol()))
    }

    // On another thread: a big diff would hold up the
    // screen; the one shown before is drawn meanwhile, and a key waits for it, see `load_stale_diff`.
    fn load_diff(&mut self) {
        self.diff_stale = false;
        self.diff_due = None;
        if self.prepare_diff() {
            self.load_pane();
        }
    }

    // The diff of the selected row, see `load_diff`, beside the files as prepared.
    fn load_pane(&mut self) {
        let work = self.diff_work();
        self.pane.load(self.repository.converted_paths(), work);
    }

    // Shows more or fewer lines around the changes of the selected file, loading its diff again.
    pub fn adjust_diff_context(&mut self, event: UserEvent) {
        if self.ctx.adjust_diff_context(event) {
            self.reload_diff();
        }
    }

    // Loads the diff of the selected row again, once the diffs are shown otherwise; one about to
    // load, or a submodule in its place, needs none.
    pub fn reload_diff(&mut self) {
        if self.diff_stale || self.diff_due.is_some() || self.shows_submodule() {
            return;
        }
        let selection = self.pane.selection();
        self.load_pane();
        if self.conflict().is_none() {
            self.pane.restore(selection);
        }
    }

    // The diff of the selected row, as work to run.
    fn diff_work(&self) -> DiffWork {
        let options = self.ctx.diff_options.get();
        let tracked_of = match self.section {
            LocalChangesSection::Staged => DiffOf::Staged {
                base: self.draft.amend_base(),
            },
            LocalChangesSection::Unstaged => DiffOf::Unstaged,
        };
        self.selected_row()
            .map(|row| {
                let untracked = row
                    .file_index()
                    .is_some_and(|i| self.files()[i].status == LocalChangeStatus::Untracked);
                // a directory shows only the files passing the filter
                let paths = if row.is_dir() && self.tree().filter().is_some() {
                    file_paths(&self.row_files(row))
                } else {
                    vec![row.path.as_ref()]
                };
                let of = if untracked {
                    DiffOf::Untracked
                } else {
                    tracked_of
                };
                self.repository.local_change_diff_work(&paths, of, options)
            })
            .unwrap_or_else(DiffWork::empty)
    }

    // Shows the conflict or the submodule of the selected row beside the files, else its diff:
    // returns whether the diff is to be loaded, as it is for a conflict too.
    fn prepare_diff(&mut self) -> bool {
        // park the submodule panel shown before, to reuse it when it is selected again
        if let Beside::Submodule(panel) = std::mem::replace(&mut self.beside, Beside::Diff) {
            self.submodule_cache = Some((panel.key().to_string(), *panel));
        }
        self.beside = match (self.load_conflict(), self.submodule_work()) {
            (Some(conflict), _) => conflict,
            // stopped once moved past, see `Job::read`
            (None, Some(work)) => Beside::SubmoduleReading(Job::read(self.tx.clone(), work)),
            (None, None) => Beside::Diff,
        };
        // the diff or conflict selected before is gone, the commit section stays
        if !self.is_commit_focused() {
            self.chosen = Focus::Files;
        }
        // a submodule has no hunks to select, the panel beside the files shows it instead; else
        // the diff loaded replaces the one shown, see `DiffPane::load`
        let submodule = self.shows_submodule();
        if submodule {
            self.pane.set_diff(None);
        }
        !submodule
    }

    // The submodule shown beside the files, see `Beside`.
    fn submodule(&self) -> Option<&SubmodulePanel<'a>> {
        match &self.beside {
            Beside::Submodule(submodule) => Some(submodule),
            _ => None,
        }
    }

    fn submodule_mut(&mut self) -> Option<&mut SubmodulePanel<'a>> {
        match &mut self.beside {
            Beside::Submodule(submodule) => Some(submodule),
            _ => None,
        }
    }

    // Whether a submodule shows beside the files, its panel or what it compares still being read.
    fn shows_submodule(&self) -> bool {
        matches!(
            self.beside,
            Beside::Submodule(_) | Beside::SubmoduleReading(_)
        )
    }

    // What the section compares of the submodule of the selected file, to read on another
    // thread, as it reads the submodule's status; None for a directory or a plain file.
    fn submodule_work(
        &self,
    ) -> Option<impl FnOnce(&Cancel) -> Option<SubmoduleGitlinks> + Send + 'static> {
        let row = self.selected_row().filter(|row| !row.is_dir())?;
        let path = row.path.clone();
        if !self.repository.is_submodule(&path) {
            return None;
        }
        let root = self.repository.path().to_path_buf();
        // the two gitlinks the section compares: the index and the working tree when unstaged,
        // the base commit and the index when staged
        let base = match self.section {
            LocalChangesSection::Unstaged => None,
            LocalChangesSection::Staged => {
                Some(self.draft.amend_base().unwrap_or("HEAD").to_string())
            }
        };
        Some(move |_: &Cancel| {
            let info = submodule_info(&root, &path)?;
            Some(match base {
                None => SubmoduleGitlinks {
                    from: info.index,
                    to: info.head,
                    uncommitted: info.uncommitted,
                },
                Some(base) => SubmoduleGitlinks {
                    from: submodule_gitlink_at(&root, &base, &path)?,
                    to: Some(info.index),
                    uncommitted: info.uncommitted,
                },
            })
        })
    }

    // The submodule of the selected file once read, shown in place of its gitlink diff; that diff
    // when it has no two gitlinks to compare, like one just added. The last panel is reused when
    // it shows the same submodule, so moving away and back is instant; only its uncommitted count
    // is read again.
    fn submodule_beside(&mut self, read: Option<SubmoduleGitlinks>) -> Beside<'a> {
        let (Some(read), Some(path)) = (read, self.selected_path()) else {
            return Beside::Diff;
        };
        let key = submodule_key(&path, &read.from, read.to.as_deref());
        if let Some((cached_key, mut panel)) = self.submodule_cache.take() {
            if cached_key == key {
                panel.set_uncommitted(read.uncommitted);
                return Beside::Submodule(Box::new(panel));
            }
        }
        Beside::Submodule(Box::new(SubmodulePanel::between(
            self.repository,
            &path,
            &read.from,
            read.to.as_deref(),
            read.uncommitted,
            &self.tx,
        )))
    }

    // What the submodule compares, once read: its panel, else the diff of its gitlink.
    fn show_submodule_read(&mut self, read: Option<SubmoduleGitlinks>) {
        self.beside = self.submodule_beside(read);
        if matches!(self.beside, Beside::Diff) {
            self.load_pane();
        }
    }
}

fn file_paths<'f>(files: &[&'f LocalChangeFile]) -> Vec<&'f str> {
    files.iter().map(|f| f.path.as_ref()).collect()
}

// The page; `focused` is false while another panel, like the refs sidebar, has the focus.
pub fn render_local_changes(
    ctx: &AppContext,
    focused: bool,
    area: Rect,
    buf: &mut Buffer,
    state: &mut LocalChangesState,
) {
    let areas = local_changes_areas(ctx, area, state);
    let shows = |panel| ctx.layout.borrow().shows(panel);
    if shows(ZoomPanel::Unstaged) {
        render_file_section(
            ctx,
            focused,
            state,
            LocalChangesSection::Unstaged,
            areas.unstaged,
            buf,
        );
    }
    if shows(ZoomPanel::Staged) {
        render_file_section(
            ctx,
            focused,
            state,
            LocalChangesSection::Staged,
            areas.staged,
            buf,
        );
    }
    if !shows(ZoomPanel::ChangesSide) {
        // another panel fills the window
    } else if let Beside::Conflict(_) | Beside::ConflictLoading(..) = state.beside {
        render_conflict(ctx, focused, state, areas.diff, buf);
    } else if state.shows_submodule() {
        render_submodule(ctx, focused, state, areas.diff, buf);
    } else {
        render_diff(ctx, focused, state, areas.diff, buf);
    }
    if shows(ZoomPanel::Commit) {
        render_commit(ctx, focused, state, areas.commit, buf);
    }
}

// the summary, a line, the description with 3 lines, and the borders
const COMMIT_AREA_HEIGHT: u16 = 1 + 1 + 3 + 2;

// Where the local changes page draws its panels.
struct LocalChangesAreas {
    unstaged: Rect,
    staged: Rect,
    diff: Rect,
    commit: Rect,
}

// What has nothing to show is a box of one row, leaving the room to the panel above it: the staged
// files with none, and the message until there is one or it takes the focus.
fn local_changes_areas(
    ctx: &AppContext,
    area: Rect,
    state: &LocalChangesState,
) -> LocalChangesAreas {
    const EMPTY_HEIGHT: u16 = 3;
    let none_staged = state.changes.staged.is_empty();
    let no_message = state.draft.is_empty() && !state.is_commit_focused();
    let mut layout = ctx.layout.borrow_mut();
    // each keeps some room
    let files_width = fit_size(
        layout.size(Panel::Files, tree_panel_width(area.width)),
        area.width,
        10,
        20,
    );
    let [files_area, right_area] =
        Layout::horizontal([Constraint::Length(files_width), Constraint::Min(0)]).areas(area);
    let commit_height = match no_message {
        true => EMPTY_HEIGHT,
        false => layout.size(Panel::Commit, COMMIT_AREA_HEIGHT),
    };
    let commit_height = fit_size(commit_height, right_area.height, 3, 3);
    let [diff_area, commit_area] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(commit_height)]).areas(right_area);
    let unstaged_height = match none_staged {
        true => files_area.height.saturating_sub(EMPTY_HEIGHT),
        false => fit_size(
            layout.size(Panel::Unstaged, files_area.height / 2),
            files_area.height,
            3,
            3,
        ),
    };
    let [unstaged_area, staged_area] =
        Layout::vertical([Constraint::Length(unstaged_height), Constraint::Min(0)])
            .areas(files_area);
    // no borders to move while a panel fills the window
    let all = layout.zoomed.is_none();
    if all {
        layout.place(Panel::Files, files_area, Edge::Right);
    }
    // the border of an empty box doesn't move
    if all && !none_staged {
        layout.place(Panel::Unstaged, unstaged_area, Edge::Bottom);
    }
    if all && !no_message {
        layout.place(Panel::Commit, commit_area, Edge::Top);
    }
    LocalChangesAreas {
        unstaged: layout.zoom(ZoomPanel::Unstaged, area, unstaged_area),
        staged: layout.zoom(ZoomPanel::Staged, area, staged_area),
        diff: layout.zoom(ZoomPanel::ChangesSide, area, diff_area),
        commit: layout.zoom(ZoomPanel::Commit, area, commit_area),
    }
}

fn render_file_section(
    ctx: &AppContext,
    focused: bool,
    state: &LocalChangesState,
    section: LocalChangesSection,
    area: Rect,
    buf: &mut Buffer,
) {
    let Section {
        tree,
        picked,
        counts,
        ..
    } = state.section_state(section);
    let (number, name, files) = match section {
        LocalChangesSection::Unstaged => (1, "Unstaged", &state.changes.unstaged),
        LocalChangesSection::Staged => (2, "Staged", &state.changes.staged),
    };
    let active = state.section == section;
    // like every panel: with the focus, not the diff, conflict or commit section beside them
    let focused = active && focused && state.is_files_focused();
    let extras = picked_note(picked.len())
        .into_iter()
        .chain(state.query_of(section).indicator(tree.filter()));
    let label = format!("[{number}] {name} ({})", files.len());
    let theme = &ctx.color_theme;
    let amending = section == LocalChangesSection::Staged && state.draft.amend.is_some();
    let warnings: &[&str] = if amending { &["amending"] } else { &[] };
    let title = warned_panel_title(&label, warnings, extras, focused, theme);
    let inner = render_panel(buf, area, title, focused, theme);
    let target = match section {
        LocalChangesSection::Unstaged => Target::Unstaged,
        LocalChangesSection::Staged => Target::Staged,
    };
    ctx.layout.borrow_mut().frame(target, area);

    let empty = if files.is_empty() {
        "No changes"
    } else {
        "No matches"
    };
    // only the section whose diff is displayed shows its cursor, quieter while another panel,
    // like the diff or the refs sidebar, has the focus, as the details' trees
    let offset = render_tree(
        buf,
        inner,
        target,
        tree,
        |i| Some(files[i].status.symbol()),
        |path| picked.contains(path),
        match (active, focused) {
            (false, _) => TreeCursor::Hidden,
            (true, false) => TreeCursor::Dim,
            (true, true) => TreeCursor::Bright,
        },
        empty,
        None,
        Some(counts),
        ctx,
    );
    let total = tree.rows().len();
    let theme = &ctx.color_theme;
    let thumb = render_panel_scrollbar(buf, area, total, offset, focused, theme);
    ctx.layout.borrow_mut().record_thumb(target, thumb);
}

fn render_diff(
    ctx: &AppContext,
    focused: bool,
    state: &mut LocalChangesState,
    area: Rect,
    buf: &mut Buffer,
) {
    let title = match state.selected_row() {
        Some(row) if row.is_root() => "/".to_string(),
        Some(row) => row.path.to_string(),
        None => String::new(),
    };
    let diff_focused = focused && state.is_diff_focused();
    let notes = state.diff_query.indicator(None).into_iter();
    let notes = notes
        .chain(ctx.diff_options.get().whitespace.note())
        .chain(loading_note(state.pane.loading_since()));
    let replaced = state.replaced_note();
    let warnings: Vec<&str> = replaced.iter().map(String::as_str).collect();
    let theme = &ctx.color_theme;
    let title = warned_panel_title(&title, &warnings, notes, diff_focused, theme);
    let search = state.diff_query.search();
    let inner = state.pane.render_panel(
        area,
        Target::ChangesSide,
        title,
        buf,
        ctx,
        diff_focused,
        search,
    );
    // with no row, the diff is empty
    if state.selected_row().is_none() {
        let message = if state.count() == 0 {
            "No local changes"
        } else {
            "No file selected"
        };
        Paragraph::new(placeholder(message, &ctx.color_theme)).render(inner, buf);
    }
}

fn render_submodule(
    ctx: &AppContext,
    focused: bool,
    state: &mut LocalChangesState,
    area: Rect,
    buf: &mut Buffer,
) {
    let path = state.selected_path().unwrap_or_default();
    let theme = &ctx.color_theme;
    let focused = focused && state.is_submodule_focused();
    let loading = match &state.beside {
        Beside::SubmoduleReading(job) => loading_note(Some(job.started())),
        _ => None,
    };
    // like every panel's, the badge after the name
    let changed = badge(" submodule changed ", theme.status_warn_fg, theme);
    let title = badged_panel_title(&path, changed, loading, focused, theme);
    if let Beside::SubmoduleReading(_) = &state.beside {
        render_panel(buf, area, title, focused, theme);
        return;
    }
    let Some(submodule) = state.submodule_mut() else {
        return;
    };
    submodule.render_framed(ctx, area, buf, title, focused);
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    // The diff beside the files, always loaded on the page.
    fn diff<'s>(state: &'s LocalChangesState) -> &'s crate::widget::diff::ParsedDiff {
        state.pane.diff().unwrap()
    }
    use crate::{
        git::SortCommit,
        path_tree::ROOT_PATH,
        test_support::{
            git::{git, GitRepository},
            ui::test_ctx,
        },
    };

    fn numbered_lines(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    // The git command of the popup asked for, to run as confirming it does, see `run_task`.
    fn confirm(state: &mut LocalChangesState) -> Result<(), String> {
        let dialog = state.take_dialog().expect("a popup asking to confirm");
        state.request = Some(Request::Task(dialog.command().unwrap()?));
        Ok(())
    }

    // Confirms the popup asked for and runs its git command.
    fn confirm_and_run(state: &mut LocalChangesState) -> Result<(), String> {
        confirm(state)?;
        state.run_task()
    }

    fn commit(state: &mut LocalChangesState) -> Result<(), String> {
        state.request = Some(Request::Task(state.commit_task()?));
        Ok(())
    }

    // The question of the popup asked for.
    fn prompt(state: &LocalChangesState) -> Option<String> {
        state.dialog()?.intro().first().cloned()
    }

    fn select_row(state: &mut LocalChangesState, path: &str) {
        let pos = state.rows().iter().position(|r| *r.path == *path).unwrap();
        state.move_cursor(pos);
        // as the next key, or drawing, does
        state.load_stale_diff();
    }

    fn paths(files: &[LocalChangeFile]) -> Vec<&str> {
        let mut paths: Vec<&str> = files.iter().map(|f| f.path.as_ref()).collect();
        paths.sort_unstable();
        paths
    }

    #[test]
    fn test_submodule_shows_its_commits_instead_of_the_gitlink_diff(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("base");
        fs::create_dir(&base)?;
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        fs::write(base.join("a.txt"), "one\n")?;
        base_repo.add(&["a.txt"]);
        base_repo.commit("init", "2024-01-01");

        let superproject = dir.path().join("super");
        fs::create_dir(&superproject)?;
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
        fs::write(sub.join("a.txt"), "two\n")?;
        sub_repo.add(&["a.txt"]);
        sub_repo.commit("second", "2024-01-03");

        let repository = Repository::load(&superproject, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "sub");
        let submodule = state.submodule().expect("the submodule panel");
        assert_eq!(submodule.subjects(), ["second"]);
        // the gitlink diff isn't shown, there is nothing to enter in it
        assert!(state.pane.diff().is_none());

        // the files have the focus; Enter focuses the submodule panel, Esc goes back; discard,
        // which leaves a submodule's checkout as it is, isn't offered
        assert!(state.is_files_focused());
        assert!(!state.keys().takes(UserEvent::Discard));
        state.enter()?;
        assert!(state.is_submodule_focused());
        assert!(!state.is_files_focused());
        // a file changed outside the app leaves the focus in the panel
        fs::write(superproject.join("other.txt"), "x\n")?;
        let files = FilesSnapshot::load(&superproject, repository.git_files())?;
        assert!(state.reload_if_changed(files));
        assert!(state.is_submodule_focused());
        state.back();
        assert!(state.is_files_focused());
        assert!(state.request_edit().is_err(), "a submodule is a directory");
        Ok(())
    }

    // The conflict and submodule panels are titled like every panel (`panel_title`): the focused
    // one's name in the focused badge, a tab in it as spaces. Their titles were built apart, the
    // name always plain, a tab dropped.
    #[test]
    fn test_conflict_and_submodule_titles_like_every_panel(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let theme = crate::test_support::ui::test_ctx().color_theme.clone();
        // the style of `label` in the title drawn, and whether it is there at all
        let title_style = |state: &mut LocalChangesState, label: &str| {
            let area = Rect::new(0, 0, 120, 30);
            let mut buf = Buffer::empty(area);
            // a submodule's commits draw their graph as the app's do
            state.prepare_graph_uploads();
            render_local_changes(
                &crate::test_support::ui::test_ctx(),
                true,
                area,
                &mut buf,
                state,
            );
            (0..area.height).find_map(|y| {
                let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                let i = row.find(&format!(" {label} "))?;
                let x = row[..i].chars().count() as u16;
                Some(buf[(x + 1, y)].style())
            })
        };
        let focused =
            |style: Option<Style>| style.and_then(|s| s.fg) == Some(theme.panel_title_focused_fg);

        // a conflicted file with a tab in its name
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let branches = diverged_branches(repo_path);
        let name = "t\tx.txt";
        branches.checkout("feature");
        fs::write(repo_path.join(name), "feature\n")?;
        branches.add(&[name]);
        branches.commit("feature tab", "2024-01-05");
        branches.checkout("master");
        fs::write(repo_path.join(name), "master\n")?;
        branches.add(&[name]);
        branches.commit("master tab", "2024-01-06");
        let _ = crate::git::git_command()
            .args(["merge", "feature"])
            .current_dir(repo_path)
            .output()?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, name);
        state.enter()?;
        assert!(state.is_conflict_focused());
        assert!(
            focused(title_style(&mut state, "t    x.txt")),
            "the conflict's title"
        );

        // a submodule focused
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("base");
        fs::create_dir(&base)?;
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        fs::write(base.join("a.txt"), "one\n")?;
        base_repo.add(&["a.txt"]);
        base_repo.commit("init", "2024-01-01");
        let superproject = dir.path().join("super");
        fs::create_dir(&superproject)?;
        let repo = GitRepository::new(&superproject);
        repo.init();
        let add = ["-c", "protocol.file.allow=always", "submodule", "add"];
        git(
            &superproject,
            &[&add[..], &[base.to_str().unwrap(), "sub"]].concat(),
        );
        repo.commit("add sub", "2024-01-02");
        let sub = superproject.join("sub");
        let sub_repo = GitRepository::new(&sub);
        fs::write(superproject.join("sub/a.txt"), "two\n")?;
        sub_repo.add(&["a.txt"]);
        sub_repo.commit("second", "2024-01-03");
        let repository = Repository::load(&superproject, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "sub");
        state.enter()?;
        assert!(state.is_submodule_focused());
        assert!(
            focused(title_style(&mut state, "sub")),
            "the submodule's title"
        );
        Ok(())
    }

    // In the app, what a submodule's row compares is read on another thread, as it reads the
    // submodule's status: its keys are those of a submodule meanwhile, and a key going into it
    // waits for it.
    #[test]
    fn test_submodule_reads_in_the_background() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("base");
        fs::create_dir(&base)?;
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        fs::write(base.join("a.txt"), "one\n")?;
        base_repo.add(&["a.txt"]);
        base_repo.commit("init", "2024-01-01");
        let superproject = dir.path().join("super");
        fs::create_dir(&superproject)?;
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
        fs::write(sub.join("a.txt"), "two\n")?;
        sub_repo.add(&["a.txt"]);
        sub_repo.commit("second", "2024-01-03");

        let repository = Repository::load(&superproject, SortCommit::Chronological, None)?;
        let ec = crate::event::EventController::without_terminal();
        let mut state = LocalChangesState::restore(&repository, test_ctx(), None, ec.sender());
        let pos = state.rows().iter().position(|r| *r.path == *"sub").unwrap();
        state.move_cursor(pos);
        // as drawing does, before it polls what loads
        state.prepare_diff();
        assert!(matches!(state.beside, Beside::SubmoduleReading(_)));
        assert!(!state.keys().takes(UserEvent::Discard));
        // as the next key does
        state.load_stale_diff();
        assert_eq!(state.submodule().unwrap().subjects(), ["second"]);
        Ok(())
    }

    #[test]
    fn test_submodule_panel_marks_its_selected_commit() -> Result<(), Box<dyn std::error::Error>> {
        use crate::test_support::ui::{column_of, find_row, row_text};
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("base");
        fs::create_dir(&base)?;
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        base_repo.commit("init", "2024-01-01");
        let superproject = dir.path().join("super");
        fs::create_dir(&superproject)?;
        let repo = GitRepository::new(&superproject);
        repo.init();
        let add = ["-c", "protocol.file.allow=always", "submodule", "add"];
        git(
            &superproject,
            &[&add[..], &[base.to_str().unwrap(), "sub"]].concat(),
        );
        repo.commit("add sub", "2024-01-02");
        let sub = superproject.join("sub");
        let sub_repo = GitRepository::new(&sub);
        sub_repo.commit("second", "2024-01-03");
        sub_repo.commit("third", "2024-01-04");

        let repository = Repository::load(&superproject, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "sub");
        state.enter()?;
        let area = Rect::new(0, 0, 120, 30);
        // as the app does before drawing
        state.update_submodule_height(area);
        state.prepare_graph_uploads();
        let mut buf = Buffer::empty(area);
        render_local_changes(&test_ctx(), true, area, &mut buf, &mut state);
        // the bar at the selected commit, the first, like the commit list's
        let title = find_row(&buf, "submodule changed");
        let border = (0..area.width)
            .rev()
            .find(|&x| {
                x < column_of(&buf, title, "submodule changed") && buf[(x, title)].symbol() == "╭"
            })
            .unwrap();
        // in the panel's padding, right before the graph, like the files' bar beside it
        let bar = |row: &str| buf[(border + 1, find_row(&buf, row))].symbol().to_string();
        assert_eq!(bar("third"), "▌");
        assert_eq!(bar("second"), " ");
        // the commits the checked-out one has, the gitlink moving forward
        assert!(row_text(&buf, title + 1).contains("2 commits added · no uncommitted files"));
        // its own keys move the selection: j, then G, and the scroll keys, which a page of two
        // commits leaves at the last
        let drawn = |state: &mut LocalChangesState| {
            let mut buf = Buffer::empty(area);
            render_local_changes(&test_ctx(), true, area, &mut buf, state);
            buf
        };
        let bar_at =
            |buf: &Buffer, row: &str| buf[(border + 1, find_row(buf, row))].symbol().to_string();
        state.step(Step::Next);
        let buf = drawn(&mut state);
        assert_eq!(
            (bar_at(&buf, "third"), bar_at(&buf, "second")),
            (" ".into(), "▌".into())
        );
        state.step(Step::First);
        assert!(state.scroll(UserEvent::PageDown));
        let buf = drawn(&mut state);
        assert_eq!(bar_at(&buf, "second"), "▌");
        Ok(())
    }

    #[test]
    fn test_submodule_checked_out_before_the_recorded_commit_still_lists_its_commits(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("base");
        fs::create_dir(&base)?;
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        fs::write(base.join("a.txt"), "one\n")?;
        base_repo.add(&["a.txt"]);
        base_repo.commit("init", "2024-01-01");
        let first = base_repo.rev_parse_head();
        fs::write(base.join("a.txt"), "two\n")?;
        base_repo.add(&["a.txt"]);
        base_repo.commit("second", "2024-01-02");

        let superproject = dir.path().join("super");
        fs::create_dir(&superproject)?;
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
        repo.commit("add sub", "2024-01-03");
        // the submodule is checked out before the commit the superproject records
        git(&superproject.join("sub"), &["checkout", "-q", &first]);

        let repository = Repository::load(&superproject, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "sub");
        let submodule = state.submodule().expect("the submodule panel");
        // the commits the recorded gitlink has that the checked-out one doesn't
        assert_eq!(submodule.subjects(), ["second"]);
        assert!(state.pane.diff().is_none());
        // said so, the gitlink moving back
        let area = Rect::new(0, 0, 120, 30);
        state.update_submodule_height(area);
        state.prepare_graph_uploads();
        let mut buf = Buffer::empty(area);
        render_local_changes(&test_ctx(), true, area, &mut buf, &mut state);
        let note = crate::test_support::ui::find_row(&buf, "submodule changed") + 1;
        let note = crate::test_support::ui::row_text(&buf, note);
        assert!(note.contains("1 commit removed, a rewind"), "{note}");
        Ok(())
    }

    #[test]
    fn test_submodule_panel_reads_its_uncommitted_count_again_when_reused(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("base");
        fs::create_dir(&base)?;
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        fs::write(base.join("a.txt"), "one\n")?;
        base_repo.add(&["a.txt"]);
        base_repo.commit("init", "2024-01-01");

        let superproject = dir.path().join("super");
        fs::create_dir(&superproject)?;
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
        fs::write(sub.join("a.txt"), "two\n")?;
        sub_repo.add(&["a.txt"]);
        sub_repo.commit("second", "2024-01-03");
        fs::write(sub.join("a.txt"), "three\n")?;
        fs::write(sub.join("one.txt"), "one\n")?;
        fs::write(superproject.join("newfile.txt"), "new\n")?;

        let repository = Repository::load(&superproject, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "sub");
        let submodule = state.submodule().expect("the submodule panel");
        assert_eq!(submodule.subjects(), ["second"]);
        assert_eq!(submodule.uncommitted(), Some(2));

        // a third uncommitted file, then away and back: the panel is reused, its count read again
        fs::write(sub.join("two.txt"), "two\n")?;
        select_row(&mut state, "newfile.txt");
        assert!(state.submodule().is_none());
        select_row(&mut state, "sub");
        let submodule = state.submodule().expect("the submodule panel");
        assert_eq!(submodule.subjects(), ["second"]);
        assert_eq!(submodule.uncommitted(), Some(3));
        Ok(())
    }

    #[test]
    fn test_staged_submodule_shows_the_staged_commits() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("base");
        fs::create_dir(&base)?;
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        fs::write(base.join("a.txt"), "one\n")?;
        base_repo.add(&["a.txt"]);
        base_repo.commit("init", "2024-01-01");

        let superproject = dir.path().join("super");
        fs::create_dir(&superproject)?;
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
        fs::write(sub.join("a.txt"), "two\n")?;
        sub_repo.add(&["a.txt"]);
        sub_repo.commit("second", "2024-01-03");

        let repository = Repository::load(&superproject, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "sub");
        assert_eq!(
            state.submodule().unwrap().subjects(),
            ["second"],
            "unstaged: index to the working tree"
        );

        // the new gitlink is staged; the staged section compares HEAD to the index
        state.select()?;
        state.load_stale_diff();
        state.focus_section(LocalChangesSection::Staged);
        state.load_stale_diff();
        select_row(&mut state, "sub");
        assert_eq!(
            state.submodule().unwrap().subjects(),
            ["second"],
            "staged: HEAD to the index"
        );
        Ok(())
    }

    #[test]
    fn test_diff_loads_once_the_cursor_settles() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(repo_path.join(name), format!("{name}\n"))?;
        }
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let shown = diff(&state).raw.clone();

        // like a held key, moving over the rows loads no diff
        for path in ["a.txt", "b.txt", "c.txt"] {
            let pos = state.rows().iter().position(|r| *r.path == *path).unwrap();
            state.move_cursor(pos);
            assert_eq!(diff(&state).raw, shown);
        }
        // the row it stops on is loaded once, before the next key or the next frame
        state.load_stale_diff();
        assert!(diff(&state).raw.contains("+c.txt"));
        Ok(())
    }

    #[test]
    fn test_diff_context_shows_more_lines_around_the_change(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(20))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        // a change in the middle, so there are lines to show on both sides
        fs::write(
            repo_path.join("a.txt"),
            numbered_lines(20).replace("line 10\n", "line 10\nnew\n"),
        )?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        state.enter()?;
        assert!(state.is_diff_focused());
        assert!(state.keys().takes(UserEvent::IncreaseDiffContext));

        let before = diff(&state).rows.len();
        state.adjust_diff_context(UserEvent::IncreaseDiffContext);
        state.load_stale_diff();
        assert!(diff(&state).rows.len() > before);
        assert!(state.is_diff_focused(), "the selection stays in the diff");
        state.adjust_diff_context(UserEvent::DecreaseDiffContext);
        state.load_stale_diff();
        assert_eq!(diff(&state).rows.len(), before);
        Ok(())
    }

    #[test]
    fn test_diff_keys_work_while_the_diff_reloads() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(20))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        let changed = numbered_lines(20).replace("line 10\n", "line 10\nnew\n");
        fs::write(repo_path.join("a.txt"), changed)?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        // loading the diffs on another thread, as the app does
        let ec = crate::event::EventController::without_terminal();
        let mut state = LocalChangesState::restore(&repository, test_ctx(), None, ec.sender());
        state.load_stale_diff();
        state.enter()?;
        state.adjust_diff_context(UserEvent::IncreaseDiffContext);
        // still in the diff while it reloads: its keys are listed, and the next one is taken
        assert!(state.is_diff_focused());
        assert!(state.keys().takes(UserEvent::IncreaseDiffContext));
        state.load_stale_diff();
        assert!(state.is_diff_focused());
        Ok(())
    }

    #[test]
    fn test_half_page_moves_the_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        for i in 0..30 {
            fs::write(repo_path.join(format!("u{i:02}.txt")), "x\n")?;
        }
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        // drawn once: the half page counts the rows the files are shown in
        let area = Rect::new(0, 0, 90, 20);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        render_local_changes(
            &crate::test_support::ui::test_ctx(),
            true,
            area,
            &mut buf,
            &mut state,
        );

        let first = state.cursor();
        state.scroll(UserEvent::HalfPageDown);
        let jumped = state.cursor();
        assert!(jumped > first, "the files didn't move");
        // down again, then back up: the same rows as coming down
        state.scroll(UserEvent::HalfPageDown);
        assert!(state.cursor() > jumped);
        state.scroll(UserEvent::HalfPageUp);
        assert_eq!(state.cursor(), jumped);
        state.scroll(UserEvent::HalfPageUp);
        assert_eq!(state.cursor(), first);
        Ok(())
    }

    #[test]
    fn test_scroll_keys_scroll_the_commit_message() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let body: String = (1..=20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        state.draft.set_message(&format!("subject\n\n{body}"));
        // the message is on the description box, its 3 lines shown
        state.focus_commit();
        state.step(Step::Next);
        let area = Rect::new(0, 0, 90, 20);
        let shown = |state: &mut LocalChangesState| {
            let mut buf = ratatui::buffer::Buffer::empty(area);
            render_local_changes(
                &crate::test_support::ui::test_ctx(),
                true,
                area,
                &mut buf,
                state,
            );
            crate::test_support::ui::dump(&buf)
        };
        let top = shown(&mut state);
        assert!(state.scroll(UserEvent::HalfPageDown));
        assert_ne!(shown(&mut state), top, "the message didn't scroll");
        // g and G pick the summary and the description, as j and k do
        assert!(state.keys().takes(UserEvent::GoToTop));
        state.step(Step::First);
        assert_eq!(state.commit_field(), Some(CommitField::Summary));
        assert!(state.keys().takes(UserEvent::GoToBottom));
        state.step(Step::Last);
        assert_eq!(state.commit_field(), Some(CommitField::Description));
        Ok(())
    }

    // The commit message is a box of one row while empty; it grows with the focus, or a message.
    #[test]
    fn test_an_empty_message_is_a_small_box() -> Result<(), Box<dyn std::error::Error>> {
        use crate::test_support::ui::{find_row, test_ctx};
        use ratatui::buffer::Buffer;

        let dir = tempfile::tempdir()?;
        GitRepository::new(dir.path()).init();
        let repository = Repository::load(dir.path(), SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        // the row the box starts at, of 20
        let top = |state: &mut LocalChangesState| {
            let area = Rect::new(0, 0, 90, 20);
            let mut buf = Buffer::empty(area);
            render_local_changes(&test_ctx(), true, area, &mut buf, state);
            assert_eq!(find_row(&buf, "[Commit]"), 19);
            find_row(&buf, "[3] Commit")
        };
        assert_eq!(top(&mut state), 17);
        state.chosen = Focus::Commit(CommitField::Summary);
        assert_eq!(top(&mut state), 20 - COMMIT_AREA_HEIGHT);
        state.chosen = Focus::Files;
        assert_eq!(top(&mut state), 17);
        state.draft.description = TextArea::new("why");
        assert_eq!(top(&mut state), 20 - COMMIT_AREA_HEIGHT);
        Ok(())
    }

    // With nothing staged, the staged files are a box of one row; once something is, half the
    // height, or what the border was dragged to.
    #[test]
    fn test_nothing_staged_is_a_small_box() -> Result<(), Box<dyn std::error::Error>> {
        use crate::test_support::ui::{find_row, row_text, test_ctx};
        use ratatui::buffer::Buffer;

        let dir = tempfile::tempdir()?;
        let git = GitRepository::new(dir.path());
        git.init();
        fs::write(dir.path().join("a.txt"), "1\n")?;
        let repository = Repository::load(dir.path(), SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let ctx = test_ctx();
        let draw = |state: &mut LocalChangesState, area: Rect| {
            let mut buf = Buffer::empty(area);
            render_local_changes(&ctx, true, area, &mut buf, state);
            buf
        };
        let area = Rect::new(0, 0, 90, 16);
        let buf = draw(&mut state, area);
        assert_eq!(find_row(&buf, "Staged (0)"), 13);
        assert!(row_text(&buf, 13).starts_with("╭ [2] Staged (0) ──"));
        assert!(row_text(&buf, 14).starts_with("│ No changes "));
        assert!(row_text(&buf, 15).starts_with("╰───"));
        // at any size
        for (width, height) in (0..30).flat_map(|w| (0..12).map(move |h| (w, h))) {
            draw(&mut state, Rect::new(0, 0, width, height));
        }

        git.add(&["a.txt"]);
        let repository = Repository::load(dir.path(), SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let buf = draw(&mut state, area);
        assert_eq!(find_row(&buf, "Staged (1)"), 8);
        Ok(())
    }

    #[test]
    fn test_rows_look_like_the_other_lists() -> Result<(), Box<dyn std::error::Error>> {
        use crate::color::ColorTheme;
        use crate::test_support::ui::{
            assert_guides_keep_color, assert_row_bg, assert_selected_keeps_text, column_of,
            find_row, panel_row, test_ctx,
        };
        use ratatui::buffer::Buffer;

        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::create_dir(repo_path.join("dir"))?;
        for file in ["dir/a.txt", "dir/b.txt", "top.txt"] {
            fs::write(repo_path.join(file), "1\n")?;
        }
        git.add(&["dir/a.txt", "dir/b.txt", "top.txt"]);
        git.commit("init", "2024-01-01");
        for file in ["dir/a.txt", "dir/b.txt", "top.txt"] {
            fs::write(repo_path.join(file), "2\n")?;
        }
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let theme = ColorTheme::default();
        let draw = |state: &mut LocalChangesState, focused: bool| {
            let area = Rect::new(0, 0, 90, 16);
            let mut buf = Buffer::empty(area);
            render_local_changes(&test_ctx(), focused, area, &mut buf, state);
            buf
        };

        for focused in [true, false] {
            select_row(&mut state, "top.txt");
            let plain = draw(&mut state, focused);
            select_row(&mut state, "dir/a.txt");
            let selected = draw(&mut state, focused);
            let y = find_row(&selected, "M a.txt");
            let row = panel_row(&selected, "Unstaged", y, 1);
            assert_row_bg(&selected, row, theme.list_selected_bg);
            assert_selected_keeps_text(&plain, &selected, row);
            assert_guides_keep_color(&selected, row, &theme);
        }

        // a picked file: across the row, its tree lines as they are
        select_row(&mut state, "dir/b.txt");
        state.toggle_visual();
        state.toggle_visual();
        select_row(&mut state, "top.txt");
        let buf = draw(&mut state, true);
        let y = find_row(&buf, "M b.txt");
        let row = panel_row(&buf, "Unstaged", y, 1);
        assert_row_bg(&buf, row, theme.list_picked_bg);
        assert_guides_keep_color(&buf, row, &theme);

        // directories in their color
        let y = find_row(&buf, " dir ");
        assert_eq!(
            buf[(column_of(&buf, y, " dir ") + 1, y)].fg,
            theme.file_tree_dir_fg
        );
        Ok(())
    }

    #[test]
    fn test_next_folder() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        for file in [
            "src/view/list.rs",
            "src/widget/w.rs",
            "src/app.rs",
            "docs/d.md",
            "tests/t.rs",
            "README",
        ] {
            let path = repo_path.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, "x\n")?;
        }
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let go = |state: &mut LocalChangesState, from: &str, toward| {
            select_row(state, from);
            state.select_next_folder(toward).unwrap();
            state.selected_path().unwrap()
        };
        // the next folder at the same depth, over the folders inside
        assert_eq!(go(&mut state, "src", Toward::Next), "tests");
        assert_eq!(go(&mut state, "src/view", Toward::Next), "src/widget");
        // none left at that depth: a level up
        assert_eq!(go(&mut state, "src/widget", Toward::Next), "tests");
        // a file goes from its folder, a file at the top from itself, round; the root to the top
        assert_eq!(go(&mut state, "src/widget/w.rs", Toward::Next), "tests");
        assert_eq!(go(&mut state, ROOT_PATH, Toward::Next), "docs");
        assert_eq!(go(&mut state, "README", Toward::Next), "docs");
        assert_eq!(go(&mut state, "src/widget", Toward::Previous), "src/view");
        assert_eq!(go(&mut state, "docs", Toward::Previous), "tests");

        // a closed folder stays closed
        select_row(&mut state, "docs");
        state.collapse();
        assert_eq!(go(&mut state, "src", Toward::Previous), "docs");
        assert!(!state.tree().is_open("docs"));

        // from the diff, on in the diff of the folder's first file
        select_row(&mut state, "src/view/list.rs");
        state.enter()?;
        assert!(state.is_diff_focused());
        state.select_next_folder(Toward::Next)?;
        assert_eq!(state.selected_path().as_deref(), Some("src/widget/w.rs"));
        assert!(state.is_diff_focused());
        Ok(())
    }

    #[test]
    fn test_next_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "a2\n")?;
        fs::create_dir(repo_path.join("dir"))?;
        fs::write(repo_path.join("dir/x.txt"), "x\n")?;
        fs::write(repo_path.join("dir/y.txt"), "y\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let files: Vec<String> = state
            .tree()
            .all_rows()
            .iter()
            .filter(|r| !r.is_dir())
            .map(|r| r.path.to_string())
            .collect();
        assert_eq!(files.len(), 3);

        // from the files, skipping the directories, back to the first after the last
        select_row(&mut state, &files[0]);
        state.select_next_file(Toward::Next)?;
        assert_eq!(state.selected_path().as_ref(), Some(&files[1]));
        state.select_next_file(Toward::Previous)?;
        state.select_next_file(Toward::Previous)?;
        assert_eq!(state.selected_path().as_ref(), Some(&files[2]));
        assert!(!state.is_diff_focused());

        // from the diff, on in the diff of the next file
        state.enter()?;
        assert!(state.is_diff_focused());
        state.select_next_file(Toward::Next)?;
        state.load_stale_diff();
        assert_eq!(state.selected_path().as_ref(), Some(&files[0]));
        assert!(state.is_diff_focused());
        // files picked change nothing: the focus used to go back to the files
        state.back();
        state.toggle_visual();
        state.toggle_visual();
        assert!(!state.picked().is_empty());
        state.enter()?;
        state.select_next_file(Toward::Next)?;
        assert_eq!(state.selected_path().as_ref(), Some(&files[1]));
        assert!(state.is_diff_focused());

        // the diff alone says whether it has the keys: once it selects nothing, the files do
        state.pane.leave();
        assert!(!state.is_diff_focused() && state.is_files_focused());
        Ok(())
    }

    #[test]
    fn test_commit_summary_and_description() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let type_keys = |state: &mut LocalChangesState, codes: &[KeyCode]| {
            for code in codes {
                state.handle_text_key(key(*code));
            }
        };

        // with no message, focusing it types the summary right away
        state.focus_commit();
        assert!(state.is_editing());
        // enter goes on to the description, tab back to the summary
        type_keys(
            &mut state,
            &[
                KeyCode::Char('s'),
                KeyCode::Enter,
                KeyCode::Char('d'),
                KeyCode::Enter,
            ],
        );
        type_keys(
            &mut state,
            &[KeyCode::Char('e'), KeyCode::Tab, KeyCode::Char('!')],
        );
        assert_eq!(state.draft.message(), "s!\n\nd\ne");
        type_keys(&mut state, &[KeyCode::Esc]);
        assert!(!state.is_editing());

        // with a message, focusing it doesn't type; j and k pick the box
        state.focus_files();
        state.focus_commit();
        assert!(!state.is_editing());
        state.step(Step::Next);
        assert_eq!(state.commit_field(), Some(CommitField::Description));
        state.step(Step::Prev);
        assert_eq!(state.commit_field(), Some(CommitField::Summary));
        // leaving the section forgets the box: back in it, the summary is selected
        state.step(Step::Next);
        state.focus_files();
        state.focus_commit();
        assert_eq!(state.commit_field(), Some(CommitField::Summary));

        // a message splits at its first line, without the blank lines between
        state.draft.set_message("subject\n\n\nbody");
        assert_eq!(state.draft.summary.text(), "subject");
        assert_eq!(state.draft.description.text(), "body");
        Ok(())
    }

    #[test]
    fn test_toggle_stage() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(30))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");

        // two hunks far enough apart to stay separate
        let modified = numbered_lines(30)
            .replace("line 2\n", "line two\n")
            .replace("line 28\n", "line twenty-eight\n");
        fs::write(repo_path.join("a.txt"), modified)?;
        fs::create_dir(repo_path.join("dir"))?;
        fs::write(repo_path.join("dir/x.txt"), "x\n")?;
        fs::write(repo_path.join("dir/y.txt"), "y\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        // stage the first hunk of a file, staying in the diff while hunks remain
        select_row(&mut state, "a.txt");
        state.enter()?;
        assert_eq!(diff(&state).hunks.len(), 2);
        state.select()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), vec!["a.txt"]);
        assert_eq!(
            paths(&state.changes.unstaged),
            vec!["a.txt", "dir/x.txt", "dir/y.txt"]
        );
        assert!(state.is_diff_focused());
        assert_eq!(diff(&state).hunks.len(), 1);

        // staging the last hunk returns to the files
        state.select()?;
        state.load_stale_diff();
        assert_eq!(
            paths(&state.changes.unstaged),
            vec!["dir/x.txt", "dir/y.txt"]
        );
        assert!(!state.is_diff_focused());

        // stage a whole directory of untracked files
        select_row(&mut state, "dir");
        state.select()?;
        state.load_stale_diff();
        assert!(state.changes.unstaged.is_empty());
        assert_eq!(
            paths(&state.changes.staged),
            vec!["a.txt", "dir/x.txt", "dir/y.txt"]
        );

        // unstage the second hunk of a staged file
        state.focus_section(LocalChangesSection::Staged);
        select_row(&mut state, "a.txt");
        state.enter()?;
        state.step(Step::Next);
        state.select()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.unstaged), vec!["a.txt"]);
        let staged_diff = repository.local_change_diff(
            &["a.txt"],
            DiffOf::Staged { base: None },
            crate::git::DiffOptions::default().context,
        );
        assert!(staged_diff.contains("+line two"));
        assert!(!staged_diff.contains("+line twenty-eight"));

        // unstage a single file from the staged directory
        state.back();
        select_row(&mut state, "dir/x.txt");
        state.select()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), vec!["a.txt", "dir/y.txt"]);

        // stage the hunk of an untracked file
        state.focus_section(LocalChangesSection::Unstaged);
        select_row(&mut state, "dir/x.txt");
        state.enter()?;
        state.select()?;
        state.load_stale_diff();
        assert_eq!(
            paths(&state.changes.staged),
            vec!["a.txt", "dir/x.txt", "dir/y.txt"]
        );

        Ok(())
    }

    #[test]
    fn test_diff_search_and_copy() -> Result<(), Box<dyn std::error::Error>> {
        use ratatui::crossterm::event::KeyModifiers;
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(30))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        let modified = numbered_lines(30)
            .replace("line 2\n", "line 2\nnew A\n")
            .replace("line 25\n", "line 25\nnew B\n");
        fs::write(repo_path.join("a.txt"), modified)?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        state.enter()?;
        assert!(state
            .selected_diff_text()
            .unwrap()
            .lines()
            .any(|l| l == "new A"));

        // the search of the diff selects the line matched; the files' query is left alone
        state.start_query();
        for c in "new".chars() {
            state.type_query_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        state.type_query_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(state.is_selecting_lines());
        assert_eq!(state.selected_diff_text().as_deref(), Some("new A"));
        assert_eq!(state.query().search(), None);
        state.search_next(Toward::Next, SearchOptions::default());
        assert_eq!(state.selected_diff_text().as_deref(), Some("new B"));
        state.search_next(Toward::Next, SearchOptions::default());
        assert_eq!(state.selected_diff_text().as_deref(), Some("new A"));

        // esc clears the search before going back
        assert!(state.clear_diff_query() && !state.clear_diff_query());
        assert!(state.is_diff_focused());
        Ok(())
    }

    #[test]
    fn test_converted_diff() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        // .bin files are diffed as text converted from them
        fs::write(repo_path.join(".gitattributes"), "*.bin diff=upper\n")?;
        git_stdout(
            repo_path,
            &["config", "diff.upper.textconv", "tr a-z A-Z <"],
        );
        fs::write(repo_path.join("a.bin"), "x\n")?;
        fs::write(repo_path.join("a.txt"), "x\n")?;
        git.add(&[".gitattributes", "a.bin", "a.txt"]);
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("a.bin"), "x\ny\n")?;
        fs::write(repo_path.join("a.txt"), "x\ny\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        // shown converted, without hunks to stage
        select_row(&mut state, "a.bin");
        assert!(diff(&state).raw.contains("+Y"));
        assert_eq!(state.enter().unwrap_err(), CONVERTED_DIFF);
        assert_eq!(state.focus(), Focus::Files);
        // the others as usual
        select_row(&mut state, "a.txt");
        state.enter()?;
        assert!(state.is_diff_focused() && !state.is_selecting_lines());
        Ok(())
    }

    // A hunk of a file that isn't UTF-8 is staged byte for byte: it used to be read with U+FFFD in
    // place of its bytes, which went into the index, see `text_from_git`.
    #[test]
    fn test_hunks_of_a_file_not_in_utf8_staged_as_they_are(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("latin1.txt"), b"x\n")?;
        git.add(&["latin1.txt"]);
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("latin1.txt"), b"x\ncaf\xe9\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "latin1.txt");
        state.enter()?;
        state.select()?;
        state.load_stale_diff();
        let staged = crate::git::git_command()
            .args(["show", ":latin1.txt"])
            .current_dir(repo_path)
            .output()?
            .stdout;
        assert_eq!(staged, b"x\ncaf\xe9\n");
        // the same file, under a name that isn't UTF-8 either, line by line
        use std::os::unix::ffi::OsStrExt;
        let name = repo_path.join(std::ffi::OsStr::from_bytes(b"\xe9t\xe9.txt"));
        fs::write(&name, b"x\n")?;
        git_stdout(repo_path, &["add", "-A"]);
        git_stdout(repo_path, &["commit", "-qm", "two"]);
        fs::write(&name, b"x\n\xe0\n\xe8\n")?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, &crate::git::text_from_git(b"\xe9t\xe9.txt"));
        state.enter()?;
        state.enter()?;
        state.select()?;
        state.load_stale_diff();
        let staged = crate::git::git_command()
            .args(["show"])
            .arg(std::ffi::OsStr::from_bytes(b":\xe9t\xe9.txt"))
            .current_dir(repo_path)
            .output()?
            .stdout;
        assert_eq!(staged, b"x\n\xe0\n");
        Ok(())
    }

    // Fewer lines around the changes stop at one: git can't apply a hunk without any, which made
    // staging fail at 0.
    #[test]
    fn test_hunks_stage_with_the_least_context() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(20))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        let modified = numbered_lines(20).replace("line 10\n", "line 10\nnew\n");
        fs::write(repo_path.join("a.txt"), modified)?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        state.enter()?;
        for _ in 0..5 {
            state.adjust_diff_context(UserEvent::DecreaseDiffContext);
        }
        assert_eq!(state.ctx.diff_options.get().context, 1);
        assert!(!state.keys().takes(UserEvent::DecreaseDiffContext));
        state.select()?;
        state.load_stale_diff();
        let staged = repository.local_change_diff(
            &["a.txt"],
            DiffOf::Staged { base: None },
            crate::git::DiffOptions::default().context,
        );
        assert!(staged.contains("+new"));
        Ok(())
    }

    // The keys of the selected file act from the files and its diff alone: blame and timeline
    // used to act on it from the commit message too.
    #[test]
    fn test_file_keys_wait_for_the_files_or_the_diff() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "b\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        assert!(state.keys().takes(UserEvent::Blame));
        state.enter()?;
        assert!(state.keys().takes(UserEvent::Timeline));
        state.focus_commit();
        state.handle_text_key(KeyEvent::from(KeyCode::Esc));
        assert!(matches!(state.focus(), Focus::Commit(_)));
        assert!(!state.keys().takes(UserEvent::Blame));
        assert!(!state.keys().takes(UserEvent::Timeline));
        Ok(())
    }

    // The keys of the files do nothing in the commit section, the focus staying there: its keys
    // leave them out, which is all that keeps them from acting.
    #[test]
    fn test_file_keys_left_out_in_the_commit_section() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "b\n")?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        state.focus_commit();
        state.handle_text_key(KeyEvent::from(KeyCode::Esc));
        assert!(matches!(state.focus(), Focus::Commit(_)));
        use UserEvent::*;
        for event in [
            Search,
            GoToNext,
            GoToPrevious,
            ToggleSelect,
            NextFile,
            PreviousFile,
            NextFolder,
            PreviousFolder,
            Discard,
            NavigateLeft,
            NavigateRight,
            ShortCopy,
            FullCopy,
            Ignore,
        ] {
            assert!(!state.keys().takes(event), "{event:?}");
        }
        Ok(())
    }

    #[test]
    fn test_toggle_stage_a_range_of_lines() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(10))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        // one hunk with three added lines
        let modified = numbered_lines(10).replace("line 5\n", "line 5\nnew A\nnew B\nnew C\n");
        fs::write(repo_path.join("a.txt"), modified)?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        state.enter()?;
        state.enter()?;
        // v and down select "new A" and "new B", which y copies and space stages
        state.toggle_visual();
        state.step(Step::Next);
        assert_eq!(state.selected_diff_name(), "lines");
        assert_eq!(state.selected_diff_text().as_deref(), Some("new A\nnew B"));
        state.select()?;
        state.load_stale_diff();
        let staged = repository.local_change_diff(
            &["a.txt"],
            DiffOf::Staged { base: None },
            crate::git::DiffOptions::default().context,
        );
        assert!(staged.contains("+new A") && staged.contains("+new B"));
        assert!(!staged.contains("+new C"));
        // on the line left, the range ended
        assert!(state.is_selecting_lines());
        assert_eq!(state.selected_diff_name(), "line");
        assert_eq!(state.selected_diff_text().as_deref(), Some("new C"));
        Ok(())
    }

    #[test]
    fn test_toggle_stage_lines() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(10))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");

        // one hunk with two added lines
        let modified = numbered_lines(10)
            .replace("line 5\n", "line 5\nnew A\n")
            .replace("line 6\n", "line 6\nnew B\n");
        fs::write(repo_path.join("a.txt"), modified)?;
        fs::write(repo_path.join("u.txt"), "u1\nu2\nu3\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let staged_diff = |path| {
            repository.local_change_diff(
                &[path],
                DiffOf::Staged { base: None },
                crate::git::DiffOptions::default().context,
            )
        };
        let unstaged_diff = |path| {
            repository.local_change_diff(
                &[path],
                DiffOf::Unstaged,
                crate::git::DiffOptions::default().context,
            )
        };

        // files -> hunks -> lines, starting on the first changed line
        select_row(&mut state, "a.txt");
        state.enter()?;
        assert_eq!(diff(&state).hunks.len(), 1);
        state.enter()?;
        assert!(state.is_selecting_lines());
        assert_eq!(state.selected_diff_text().as_deref(), Some("new A"));

        // stage a single line, staying in line mode on the next changed line
        state.select()?;
        state.load_stale_diff();
        assert!(staged_diff("a.txt").contains("+new A"));
        assert!(!staged_diff("a.txt").contains("+new B"));
        assert!(unstaged_diff("a.txt").contains("+new B"));
        assert!(state.is_selecting_lines());
        assert_eq!(state.selected_diff_text().as_deref(), Some("new B"));

        // staging the last line returns to the files
        state.select()?;
        state.load_stale_diff();
        assert!(staged_diff("a.txt").contains("+new B"));
        assert!(!state.is_diff_focused());
        assert!(!state.is_selecting_lines());

        // unstage a single line
        state.focus_section(LocalChangesSection::Staged);
        select_row(&mut state, "a.txt");
        state.enter()?;
        state.enter()?;
        state.select()?;
        state.load_stale_diff();
        assert!(!staged_diff("a.txt").contains("+new A"));
        assert!(staged_diff("a.txt").contains("+new B"));

        // back from lines goes to hunks, then to files
        assert!(state.back());
        assert!(state.is_diff_focused() && !state.is_selecting_lines());
        assert!(state.back());
        assert!(!state.is_diff_focused());
        assert!(!state.back());

        // stage one line of an untracked file
        state.focus_section(LocalChangesSection::Unstaged);
        select_row(&mut state, "u.txt");
        state.enter()?;
        state.enter()?;
        state.select()?;
        state.load_stale_diff();
        let staged = staged_diff("u.txt");
        assert!(staged.contains("new file mode") && staged.contains("+u1"));
        assert!(!staged.contains("+u2"));

        // stage the rest of it, then unstage only its last line
        state.back();
        state.back();
        state.select()?;
        state.load_stale_diff();
        state.focus_section(LocalChangesSection::Staged);
        select_row(&mut state, "u.txt");
        state.enter()?;
        state.enter()?;
        state.step(Step::Last);
        state.select()?;
        state.load_stale_diff();
        let staged = staged_diff("u.txt");
        assert!(staged.contains("+u1") && staged.contains("+u2"));
        assert!(!staged.contains("+u3"));

        Ok(())
    }

    #[test]
    fn test_a_reload_keeps_where_the_keys_go() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(5))?;
        git.add(&["a.txt"]);
        git.commit("first", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "changed\n")?;
        let repository = reload(repo_path);

        // in the diff beside the files
        let mut state = LocalChangesState::load(&repository);
        assert!(state.is_files_focused());
        state.enter()?;
        assert!(state.is_diff_focused());
        let reloaded = LocalChangesState::restore(
            &repository,
            test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        assert!(reloaded.is_diff_focused());

        // in the commit section, a box being typed into only staying selected
        let mut state = LocalChangesState::load(&repository);
        state.focus_commit();
        assert!(state.is_editing());
        let reloaded = LocalChangesState::restore(
            &repository,
            test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        assert!(reloaded.is_commit_focused());
        assert!(!reloaded.is_editing());

        // and on the files
        let mut state = LocalChangesState::load(&repository);
        state.focus_commit();
        state.focus_files();
        let reloaded = LocalChangesState::restore(
            &repository,
            test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        assert!(reloaded.is_files_focused());
        Ok(())
    }

    // The repository loaded again, as the app does after a git command or a change made outside.
    fn reload(path: &std::path::Path) -> Repository {
        Repository::load(path, SortCommit::Chronological, None).unwrap()
    }

    // The amend checkbox looks as a click on it works: lit while typing the message, which the
    // click ends first, dimmed during an operation, where amending can't start.
    #[test]
    fn test_amend_checkbox_lit_where_a_click_toggles() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("first", "2024-01-01");
        let checkbox = |state: &mut LocalChangesState| {
            let ctx = test_ctx();
            let area = Rect::new(0, 0, 120, 20);
            let mut buf = Buffer::empty(area);
            render_local_changes(&ctx, true, area, &mut buf, state);
            let at = (0..area.height).find_map(|y| {
                let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                let i = row.find("Amend")?;
                Some((row[..i].chars().count() as u16, y))
            });
            let at = at.expect("the amend checkbox drawn");
            let fg = buf[at].style().fg;
            let theme = &ctx.color_theme;
            assert!(fg == Some(theme.fg) || fg == Some(theme.muted_fg), "{fg:?}");
            fg == Some(theme.fg)
        };

        let repository = reload(repo_path);
        let mut state = LocalChangesState::load(&repository);
        assert!(checkbox(&mut state));
        state.focus_commit();
        assert!(state.is_editing());
        assert!(checkbox(&mut state));

        let head = git_stdout(repo_path, &["rev-parse", "HEAD"]);
        fs::write(repo_path.join(".git/MERGE_HEAD"), head)?;
        let repository = reload(repo_path);
        let mut state = LocalChangesState::load(&repository);
        assert!(!checkbox(&mut state));
        Ok(())
    }

    #[test]
    fn test_toggle_amend() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("first", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "a\nmore\n")?;
        fs::write(repo_path.join("b.txt"), "b\n")?;
        git.add(&["a.txt", "b.txt"]);
        git.commit("second\n\nbody", "2024-01-02");

        // already staged before amending
        fs::write(repo_path.join("c.txt"), "c\n")?;
        git.add(&["c.txt"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        state.draft.set_message("draft");
        assert_eq!(paths(&state.changes.staged), vec!["c.txt"]);

        // 3, down to the checkbox, enter: the last commit is combined with the staged changes
        state.toggle_amend()?;
        state.load_stale_diff();
        assert_eq!(
            paths(&state.changes.staged),
            vec!["a.txt", "b.txt", "c.txt"]
        );
        assert_eq!(state.draft.message(), "second\n\nbody");

        // the staged diff includes the change made by the last commit
        state.focus_section(LocalChangesSection::Staged);
        select_row(&mut state, "a.txt");
        assert!(diff(&state).raw.contains("+more"));

        // unstaging while amending removes the file from the amended commit
        select_row(&mut state, "b.txt");
        state.select()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), vec!["a.txt", "c.txt"]);
        assert_eq!(paths(&state.changes.unstaged), vec!["b.txt"]);

        // the staged and the commit titles say so alike
        let area = Rect::new(0, 0, 120, 20);
        let mut buf = Buffer::empty(area);
        render_local_changes(
            &crate::test_support::ui::test_ctx(),
            true,
            area,
            &mut buf,
            &mut state,
        );
        let mut notes = vec![];
        for y in 0..area.height {
            let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
            for (i, _) in row.match_indices("amending") {
                let x = row[..i].chars().count() as u16;
                notes.push(buf[(x, y)].style());
            }
        }
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(notes[0], notes[1]);
        // what the section shows first, then what is picked, as on every panel
        select_row(&mut state, "a.txt");
        state.toggle_visual();
        state.toggle_visual();
        let mut buf = Buffer::empty(area);
        render_local_changes(
            &crate::test_support::ui::test_ctx(),
            true,
            area,
            &mut buf,
            &mut state,
        );
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let staged = rows.iter().find(|row| row.contains("[2] Staged")).unwrap();
        assert!(
            staged.contains("Staged (2)  amending · 1 picked"),
            "{staged}"
        );

        // an operation starting meanwhile leaves A to stop amending, not to start it
        let merging = || -> Result<Repository, Box<dyn std::error::Error>> {
            let head = git_stdout(repo_path, &["rev-parse", "HEAD"]);
            fs::write(repo_path.join(".git/MERGE_HEAD"), head)?;
            let repository = reload(repo_path);
            fs::remove_file(repo_path.join(".git/MERGE_HEAD"))?;
            Ok(repository)
        };
        let merging_repository = merging()?;
        let during = LocalChangesState::restore(
            &merging_repository,
            crate::test_support::ui::test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        assert!(during.keys().takes(UserEvent::ToggleAmend));

        // the draft survives a refresh
        let mut reloaded = LocalChangesState::restore(
            &repository,
            crate::test_support::ui::test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        reloaded.load_stale_diff();
        assert_eq!(paths(&reloaded.changes.staged), vec!["a.txt", "c.txt"]);

        // turning amend off restores the staged section and the typed message
        state.toggle_amend()?;
        state.load_stale_diff();
        assert_eq!(state.draft.message(), "draft");
        state.load_stale_diff();
        let merging_repository = merging()?;
        let during = LocalChangesState::restore(
            &merging_repository,
            crate::test_support::ui::test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        assert!(!during.keys().takes(UserEvent::ToggleAmend));
        assert_eq!(paths(&state.changes.staged), vec!["b.txt", "c.txt"]);
        assert_eq!(state.changes.staged[0].status, LocalChangeStatus::Deleted);

        Ok(())
    }

    #[test]
    fn test_amend_stops_when_head_moves() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("first", "2024-01-01");
        git_stdout(repo_path, &["branch", "other"]);
        fs::write(repo_path.join("a.txt"), "b\n")?;
        git.add(&["a.txt"]);
        git.commit("second", "2024-01-02");

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        state.draft.set_message("draft");
        state.toggle_amend()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), vec!["a.txt"]);

        // another branch checked out: its HEAD isn't what was amended, the typed message is back
        git.checkout("other");
        let repository = reload(repo_path);
        let state = LocalChangesState::restore(
            &repository,
            crate::test_support::ui::test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        assert!(state.draft.amend.is_none());
        assert!(state.changes.staged.is_empty());
        assert_eq!(state.draft.message(), "draft");
        Ok(())
    }

    // A commit made before the next reload isn't the one amended: its message would be replaced.
    #[test]
    fn test_amend_refused_once_head_moved() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("first", "2024-01-01");

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        state.toggle_amend()?;
        state.load_stale_diff();
        fs::write(repo_path.join("a.txt"), "b\n")?;
        git.add(&["a.txt"]);
        git.commit("made meanwhile", "2024-01-02");
        let head = git_stdout(repo_path, &["rev-parse", "HEAD"]);

        let err = crate::git::run_task(repo_path, &state.commit_task()?).unwrap_err();
        assert!(err.contains("changed meanwhile"), "{err}");
        assert_eq!(git_stdout(repo_path, &["rev-parse", "HEAD"]), head);
        Ok(())
    }

    #[test]
    fn test_edit_stop_amends_the_commit() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git_stdout(repo_path, &["config", key, value]);
        }
        git.commit("first", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("second", "2024-01-02");
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        // amending the last commit, then a rebase stops to edit it: the stop's amend takes over
        state.toggle_amend()?;
        state.load_stale_diff();
        let status = crate::git::git_command()
            .args(["rebase", "-q", "-i", "HEAD~1"])
            .env("GIT_SEQUENCE_EDITOR", "sed -i 1s/^pick/edit/")
            .current_dir(repo_path)
            .status()?;
        assert!(status.success());
        state.reload_repository();
        assert_eq!(
            state.repository.operation_in_progress(),
            Some(Operation::Rebase)
        );
        assert!(state.editing_commit());
        assert_eq!(state.draft.message(), "second");
        // the commit being edited stays amended
        let refused = state.toggle_amend().unwrap_err();
        assert!(refused.contains("being edited is amended"), "{refused}");
        // going on, amending stops
        git_stdout(repo_path, &["rebase", "--continue"]);
        state.reload();
        state.load_stale_diff();
        assert!(!state.editing_commit());
        assert!(state.draft.amend.is_none());
        Ok(())
    }

    // Stashing the picked files, all hidden by the filter, stashes nothing: refused, rather than
    // every file stashed.
    #[test]
    fn test_stash_of_picked_files_the_filter_hides_is_refused(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        fs::write(repo_path.join("b.txt"), "b\n")?;
        git.add(&["a.txt", "b.txt"]);
        git.commit("c1", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "A\n")?;
        fs::write(repo_path.join("b.txt"), "B\n")?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        state.toggle_visual();
        state.toggle_visual();
        use ratatui::crossterm::event::KeyModifiers;
        state.start_query();
        state.type_query_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        state.type_query_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let refused = state.start_stash().unwrap_err();
        assert_eq!(refused, "No local changes in the picked files");
        Ok(())
    }

    #[test]
    fn test_amend_root_commit() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("root", "2024-01-01");

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        state.toggle_amend()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), vec!["a.txt"]);
        assert_eq!(state.changes.staged[0].status, LocalChangeStatus::Added);
        Ok(())
    }

    fn git_stdout(repo_path: &std::path::Path, args: &[&str]) -> String {
        let output = crate::git::git_command()
            .args(args)
            .current_dir(repo_path)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    #[test]
    fn test_keys_where_they_work() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let shown = |state: &LocalChangesState| -> Vec<String> {
            state.keys().hints().into_iter().map(|(_, s)| s).collect()
        };

        // nothing unstaged: no row to stage, pick, edit or filter; stashing and committing work
        state.focus_section(LocalChangesSection::Unstaged);
        let keys = state.keys();
        for event in [
            UserEvent::Select,
            UserEvent::ToggleSelect,
            UserEvent::Edit,
            UserEvent::Search,
            UserEvent::Ignore,
        ] {
            assert!(!keys.takes(event), "{event:?}");
        }
        assert!(keys.takes(UserEvent::Stash));
        assert!(shown(&state).contains(&"commit".to_string()));

        // on the staged root, staging works but not editing or ignoring; on the file, all
        state.focus_section(LocalChangesSection::Staged);
        assert!(state.keys().takes(UserEvent::Select));
        assert!(!state.keys().takes(UserEvent::Edit));
        assert!(!state.keys().takes(UserEvent::Ignore));
        select_row(&mut state, "a.txt");
        assert!(state.keys().takes(UserEvent::Edit));
        assert!(state.keys().takes(UserEvent::Ignore));

        // nothing staged: c says so, unlisted
        git_stdout(repo_path, &["reset", "-q"]);
        state.reload();
        state.load_stale_diff();
        state.focus_section(LocalChangesSection::Staged);
        state.load_stale_diff();
        assert!(state.keys().takes(UserEvent::Commit));
        assert!(!shown(&state).contains(&"commit".to_string()));
        Ok(())
    }

    #[test]
    fn test_commit() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        // committing goes through the user's git config, so do not depend on it
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            git_stdout(repo_path, &["config", key, value]);
        }

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        // nothing staged, then no message
        state.draft.set_message("first change");
        assert!(commit(&mut state).is_err());
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        state.reload();
        state.load_stale_diff();

        // c with an empty message starts typing it instead
        state.draft.set_message("");
        state.commit()?;
        assert!(state.is_editing());
        state.back();
        state.back();

        // in the commit section, space and e type the message, enter asks to commit
        state.focus_commit();
        state.select()?;
        state.load_stale_diff();
        assert!(state.is_editing());
        state.back();
        state.request_edit()?;
        assert!(state.is_editing());
        state.back();
        state.draft.set_message("typed");
        state.enter()?;
        assert!(state.dialog().and_then(GitDialog::commit_preview).is_some());
        state.take_dialog();
        assert!(state.is_commit_focused());
        state.back();

        // enter on the empty unstaged files goes on to committing too
        state.focus_section(LocalChangesSection::Unstaged);
        state.enter()?;
        assert!(state.dialog().and_then(GitDialog::commit_preview).is_some());
        state.take_dialog();
        state.back();
        // and on the empty staged ones back to the unstaged
        git_stdout(repo_path, &["reset", "-q"]);
        state.reload();
        state.load_stale_diff();
        state.focus_section(LocalChangesSection::Staged);
        state.enter()?;
        assert_eq!(state.section, LocalChangesSection::Unstaged);
        // which, empty, still commits
        git.add(&["a.txt"]);
        state.reload();
        state.load_stale_diff();
        state.enter()?;
        assert!(state.dialog().and_then(GitDialog::commit_preview).is_some());
        state.take_dialog();
        assert!(state.is_commit_focused());
        state.back();

        // c with a message asks to confirm the commit, showing it
        state.draft.set_message("first change\n\nbody");
        state.commit()?;
        let Some(preview) = state.dialog().and_then(GitDialog::commit_preview) else {
            panic!("no commit to confirm");
        };
        assert_eq!(
            preview.kind,
            CommitKind::New {
                branch: Some("master".into()),
                finishing: None
            }
        );
        assert_eq!(
            preview.kind.sentence(),
            ("Commit to".into(), "master".into())
        );
        assert_eq!(preview.subject, "first change");
        assert_eq!(preview.body, vec!["body"]);
        let files: Vec<_> = preview
            .files
            .iter()
            .map(|f| (f.status, f.path.as_ref()))
            .collect();
        assert_eq!(files, vec![(LocalChangeStatus::Added, "a.txt")]);
        confirm(&mut state)?;
        state.run_task()?;
        assert_eq!(
            git_stdout(repo_path, &["log", "-1", "--format=%B"]),
            "first change\n\nbody"
        );
        assert!(state.changes.staged.is_empty());
        assert!(state.draft.is_empty());

        // amend with another staged file, keeping the message of HEAD
        fs::write(repo_path.join("b.txt"), "b\n")?;
        git.add(&["b.txt"]);
        state.reload();
        state.load_stale_diff();
        state.toggle_amend()?;
        state.load_stale_diff();
        commit(&mut state)?;
        state.run_task()?;
        assert_eq!(git_stdout(repo_path, &["rev-list", "--count", "HEAD"]), "2");
        assert_eq!(
            git_stdout(repo_path, &["log", "-1", "--format=%s"]),
            "first change"
        );
        assert_eq!(
            git_stdout(repo_path, &["show", "--name-only", "--format=", "HEAD"]),
            "a.txt\nb.txt"
        );
        assert!(state.draft.amend.is_none());

        Ok(())
    }

    // File names that aren't UTF-8 are staged, unstaged, discarded and ignored as they are: two
    // used to be shown as one, U+FFFD in place of their bytes, which matched no file in git.
    #[test]
    fn test_names_not_in_utf8() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        let name = |b: &[u8]| repo_path.join(std::ffi::OsStr::from_bytes(b));
        fs::write(name(b"caf\xe9.txt"), "e\n")?;
        fs::write(name(b"caf\xe8.txt"), "e\n")?;
        // an ignore file in Latin-1 already
        fs::write(repo_path.join(".gitignore"), b"/d\xe9j\xe0\n")?;
        let (e9, e8) = (
            crate::git::text_from_git(b"caf\xe9.txt"),
            crate::git::text_from_git(b"caf\xe8.txt"),
        );
        assert_ne!(e9, e8);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let staged = || {
            crate::git::git_command()
                .args(["diff", "--cached", "--name-only", "-z"])
                .current_dir(repo_path)
                .output()
                .unwrap()
                .stdout
        };

        // staged as itself
        select_row(&mut state, &e9);
        state.select()?;
        state.load_stale_diff();
        assert_eq!(staged(), b"caf\xe9.txt\0");
        // and unstaged
        state.focus_section(LocalChangesSection::Staged);
        select_row(&mut state, &e9);
        state.select()?;
        state.load_stale_diff();
        assert!(staged().is_empty());
        state.focus_section(LocalChangesSection::Unstaged);

        // ignored as itself, the lines before kept as they were
        select_row(&mut state, &e8);
        state.ignore_selected()?;
        assert_eq!(
            fs::read(repo_path.join(".gitignore"))?,
            b"/d\xe9j\xe0\n/caf\xe8.txt\n"
        );

        // discarded, an untracked file gone
        select_row(&mut state, &e9);
        state.request_discard()?;
        confirm_and_run(&mut state)?;
        assert!(!name(b"caf\xe9.txt").exists());
        Ok(())
    }

    #[test]
    fn test_discard() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(30))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");

        let modified = numbered_lines(30)
            .replace("line 2\n", "line two\n")
            .replace("line 28\n", "line twenty-eight\n");
        fs::write(repo_path.join("a.txt"), &modified)?;
        fs::create_dir(repo_path.join("dir"))?;
        fs::write(repo_path.join("dir/u.txt"), "u\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        // cancelling keeps the changes
        select_row(&mut state, "a.txt");
        state.enter()?;
        state.request_discard()?;
        assert!(state.take_dialog().is_some());
        assert_eq!(fs::read_to_string(repo_path.join("a.txt"))?, modified);

        // discard the first hunk
        state.request_discard()?;
        confirm_and_run(&mut state)?;
        let content = fs::read_to_string(repo_path.join("a.txt"))?;
        assert!(content.contains("line 2\n") && content.contains("line twenty-eight\n"));
        assert_eq!(diff(&state).hunks.len(), 1);

        // discard only the removal of "line 28", which brings it back next to the added line
        state.enter()?;
        state.enter()?;
        state.request_discard()?;
        confirm_and_run(&mut state)?;
        let content = fs::read_to_string(repo_path.join("a.txt"))?;
        assert!(content.contains("line 28\nline twenty-eight\n"));

        // discard a directory of untracked files
        state.back();
        state.back();
        select_row(&mut state, "dir");
        state.request_discard()?;
        confirm_and_run(&mut state)?;
        assert!(!repo_path.join("dir/u.txt").exists());

        // nothing is discarded from the staged section
        git.add(&["a.txt"]);
        state.reload();
        state.load_stale_diff();
        state.focus_section(LocalChangesSection::Staged);
        state.request_discard()?;
        assert!(state.dialog().is_none());

        Ok(())
    }

    #[test]
    fn test_root_row() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "a\n")?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "a\nb\n")?;
        fs::write(repo_path.join("u.txt"), "u\n")?;
        fs::create_dir(repo_path.join("dir"))?;
        fs::write(repo_path.join("dir/x.txt"), "x\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        // the root row is selected first, and shows the diff of everything
        assert!(state.selected_row().unwrap().is_root());
        assert!(diff(&state).raw.contains("+b"));

        // stage all, including untracked files
        state.select()?;
        state.load_stale_diff();
        assert!(state.changes.unstaged.is_empty());
        assert_eq!(
            paths(&state.changes.staged),
            vec!["a.txt", "dir/x.txt", "u.txt"]
        );

        // unstage all
        state.focus_section(LocalChangesSection::Staged);
        select_row(&mut state, ROOT_PATH);
        state.select()?;
        state.load_stale_diff();
        assert!(state.changes.staged.is_empty());

        // discard all
        state.focus_section(LocalChangesSection::Unstaged);
        select_row(&mut state, ROOT_PATH);
        state.request_discard()?;
        assert_eq!(
            prompt(&state),
            Some("Discard the unstaged changes to all files".into())
        );
        confirm_and_run(&mut state)?;
        assert!(state.changes.unstaged.is_empty());
        assert_eq!(fs::read_to_string(repo_path.join("a.txt"))?, "a\n");
        assert!(!repo_path.join("u.txt").exists());

        Ok(())
    }

    #[test]
    fn test_collapse() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::create_dir_all(repo_path.join("src/sub"))?;
        fs::write(repo_path.join("src/sub/a.rs"), "a\n")?;
        fs::write(repo_path.join("src/b.rs"), "b\n")?;
        fs::write(repo_path.join("README"), "r\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let visible = |state: &LocalChangesState| -> Vec<String> {
            state.rows().iter().map(|r| r.path.to_string()).collect()
        };
        let selected = |state: &LocalChangesState| state.selected_path().unwrap();
        assert_eq!(
            visible(&state),
            vec![":/", "src", "src/sub", "src/sub/a.rs", "src/b.rs", "README"]
        );

        // left from a file goes to its directory, then collapses it
        select_row(&mut state, "src/sub/a.rs");
        state.collapse();
        assert_eq!(selected(&state), "src/sub");
        state.collapse();
        assert_eq!(
            visible(&state),
            vec![":/", "src", "src/sub", "src/b.rs", "README"]
        );

        // a top level file goes up to the root
        select_row(&mut state, "README");
        state.collapse();
        assert_eq!(selected(&state), ":/");

        // right expands again
        select_row(&mut state, "src/sub");
        state.expand();
        assert_eq!(visible(&state).len(), 6);

        // a collapsed directory stays collapsed after staging, and stages everything inside
        state.collapse();
        state.select()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), vec!["src/sub/a.rs"]);
        state.focus_section(LocalChangesSection::Staged);
        assert_eq!(
            visible(&state),
            vec![":/", "src", "src/sub", "src/sub/a.rs"]
        );
        state.focus_section(LocalChangesSection::Unstaged);
        assert_eq!(visible(&state), vec![":/", "src", "src/b.rs", "README"]);

        // collapsing the root hides everything
        select_row(&mut state, ":/");
        state.collapse();
        assert_eq!(visible(&state), vec![":/"]);

        Ok(())
    }

    fn type_query(state: &mut LocalChangesState, text: &str) {
        state.start_query();
        for c in text.chars() {
            state.type_query_key(key(KeyCode::Char(c)));
        }
        state.type_query_key(key(KeyCode::Enter));
    }

    // Coming back to the page or refreshing it keeps how each section shows its files: as a list or
    // a tree, its folders opened or closed, its search and filter.
    #[test]
    fn test_sections_shown_alike_once_restored() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::create_dir_all(repo_path.join("s"))?;
        fs::create_dir_all(repo_path.join("u"))?;
        fs::write(repo_path.join("s/x.txt"), "x\n")?;
        git.add(&["s/x.txt"]);
        fs::write(repo_path.join("u/a.txt"), "a\n")?;
        fs::write(repo_path.join("u/b.txt"), "b\n")?;
        fs::write(repo_path.join("top.txt"), "t\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let visible = |state: &mut LocalChangesState, section| -> Vec<String> {
            state.focus_section(section);
            state.rows().iter().map(|r| r.path.to_string()).collect()
        };
        state.toggle_tree_view();
        type_query(&mut state, "a");
        state.focus_section(LocalChangesSection::Staged);
        select_row(&mut state, "s");
        state.collapse();
        let unstaged = visible(&mut state, LocalChangesSection::Unstaged);
        let staged = visible(&mut state, LocalChangesSection::Staged);
        assert_eq!(staged, vec![":/", "s"]);

        let repository = reload(repo_path);
        let mut state = LocalChangesState::restore(
            &repository,
            crate::test_support::ui::test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        assert_eq!(visible(&mut state, LocalChangesSection::Staged), staged);
        assert_eq!(visible(&mut state, LocalChangesSection::Unstaged), unstaged);
        assert_eq!(state.tree().view(), TreeView::List);
        assert_eq!(
            state
                .section_state(LocalChangesSection::Unstaged)
                .tree
                .filter(),
            Some("a")
        );
        Ok(())
    }

    #[test]
    fn test_filter() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::create_dir_all(repo_path.join("src/view"))?;
        fs::create_dir(repo_path.join("docs"))?;
        fs::write(repo_path.join("src/view/list.rs"), "l\n")?;
        fs::write(repo_path.join("src/app.rs"), "a\n")?;
        fs::write(repo_path.join("docs/list.md"), "d\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let visible = |state: &LocalChangesState| -> Vec<String> {
            state.rows().iter().map(|r| r.path.to_string()).collect()
        };

        // / filters the files, then staging everything shown stages only the matching files
        type_query(&mut state, "list");
        assert_eq!(
            state
                .section_state(LocalChangesSection::Unstaged)
                .tree
                .filter(),
            Some("list")
        );
        assert_eq!(
            visible(&state),
            vec![
                ":/",
                "docs",
                "docs/list.md",
                "src",
                "src/view",
                "src/view/list.rs"
            ]
        );
        select_row(&mut state, ROOT_PATH);
        state.select()?;
        state.load_stale_diff();
        assert_eq!(
            paths(&state.changes.staged),
            vec!["docs/list.md", "src/view/list.rs"]
        );
        assert_eq!(paths(&state.changes.unstaged), vec!["src/app.rs"]);

        // nothing left matches in the unstaged section; the staged one has no filter of its own
        assert!(visible(&state).is_empty());
        state.focus_section(LocalChangesSection::Staged);
        assert_eq!(visible(&state).len(), 6);
        assert_eq!(
            state
                .section_state(LocalChangesSection::Staged)
                .tree
                .filter(),
            None
        );

        // esc clears the filter of the section it is in only
        assert!(!state.clear_query(SearchOptions::default()));
        state.focus_section(LocalChangesSection::Unstaged);
        assert!(visible(&state).is_empty());
        assert!(state.clear_query(SearchOptions::default()));
        assert!(!state.clear_query(SearchOptions::default()));
        assert_eq!(visible(&state), vec![":/", "src", "src/app.rs"]);

        Ok(())
    }

    #[test]
    fn test_ignore_picked_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        for name in ["a.txt", "b.txt"] {
            fs::write(repo_path.join(name), "x\n")?;
        }
        git.add(&["a.txt", "b.txt"]);
        git.commit("init", "2024-01-01");
        for name in ["a.txt", "b.txt"] {
            fs::write(repo_path.join(name), "changed\n")?;
        }
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        select_row(&mut state, "a.txt");
        state.toggle_visual();
        select_row(&mut state, "b.txt");
        state.toggle_visual();
        // it acts on the picks wherever the cursor is, on the root row too, as its key says
        select_row(&mut state, ROOT_PATH);
        assert!(state.keys().takes(UserEvent::Ignore));
        let message = state.ignore_selected()?;
        assert!(message.contains("a.txt") && message.contains("b.txt"));
        assert_eq!(
            fs::read_to_string(repo_path.join(".gitignore"))?,
            "/a.txt\n/b.txt\n"
        );
        Ok(())
    }

    // Ignore adds what is picked, shown or not: a pick in a closed directory used to be left
    // out, as only the rows shown were looked at.
    #[test]
    fn test_ignore_picks_in_a_closed_directory() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::create_dir(repo_path.join("dir"))?;
        fs::write(repo_path.join("dir/u.txt"), "u\n")?;
        fs::write(repo_path.join("dir/v.txt"), "v\n")?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        select_row(&mut state, "dir/u.txt");
        state.toggle_visual();
        state.toggle_visual();
        select_row(&mut state, "dir");
        state.collapse();
        assert!(!state.tree().rows().iter().any(|r| *r.path == *"dir/u.txt"));
        state.ignore_selected()?;
        assert_eq!(
            fs::read_to_string(repo_path.join(".gitignore"))?,
            "/dir/u.txt\n"
        );
        Ok(())
    }

    #[test]
    fn test_single_target_file_does_not_expand_a_picked_directory(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::create_dir(repo_path.join("dir"))?;
        fs::write(repo_path.join("dir/u.txt"), "u\n")?;
        fs::write(repo_path.join("b.txt"), "b\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "dir");
        state.toggle_visual();
        assert_eq!(
            state.single_target_file(),
            None,
            "a directory is not a file"
        );

        // one picked file, exact
        state.clear_picks();
        select_row(&mut state, "dir/u.txt");
        state.toggle_visual();
        state.toggle_visual();
        assert_eq!(state.single_target_file(), Some("dir/u.txt"));

        // another pick leaves no one file
        select_row(&mut state, "b.txt");
        state.toggle_visual();
        state.toggle_visual();
        assert_eq!(state.single_target_file(), None);
        Ok(())
    }

    // From the files, e opens the picked files; from the diff, the file of the hunk selected at
    // its first line, in a folder's diff too. From the diff it opened the picked files.
    #[test]
    fn test_edit_from_the_diff_opens_its_file_at_the_line() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::create_dir(repo_path.join("d"))?;
        for file in ["d/a.txt", "d/b.txt", "x.txt"] {
            fs::write(repo_path.join(file), "1\n2\n3\n")?;
        }
        git.add(&["d/a.txt", "d/b.txt", "x.txt"]);
        git.commit("init", "2024-01-01");
        for file in ["d/a.txt", "d/b.txt", "x.txt"] {
            fs::write(repo_path.join(file), "1\n2\nthree\n")?;
        }

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "x.txt");
        state.toggle_visual();
        state.toggle_visual();
        select_row(&mut state, "d");
        state.request_edit()?;
        let request = state.take_external_request();
        assert_eq!(
            request,
            Some(ExternalRequest::Editor(vec![repo_path.join("x.txt")], None))
        );
        // into the folder's diff, on the hunk of b.txt
        state.enter()?;
        state.step(Step::Last);
        assert_eq!(state.diff_file().as_deref(), Some("d/b.txt"));
        state.request_edit()?;
        let request = state.take_external_request();
        assert_eq!(
            request,
            Some(ExternalRequest::Editor(
                vec![repo_path.join("d/b.txt")],
                Some(1)
            ))
        );
        Ok(())
    }

    // From the root row, above every file, the next file is the first: the second was, the first
    // only reached by going round.
    #[test]
    fn test_next_file_from_the_root_row_is_the_first() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        GitRepository::new(repo_path).init();
        for file in ["a.txt", "b.txt"] {
            fs::write(repo_path.join(file), "x\n")?;
        }
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        for view in [TreeView::Tree, TreeView::List] {
            select_row(&mut state, ROOT_PATH);
            if view == TreeView::List {
                state.toggle_tree_view();
            }
            state.select_next_file(Toward::Next)?;
            assert_eq!(state.selected_path().as_deref(), Some("a.txt"), "{view:?}");
        }
        Ok(())
    }

    #[test]
    fn test_edit_opens_only_the_exact_picked_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::create_dir(repo_path.join("dir"))?;
        fs::write(repo_path.join("dir/u.txt"), "u\n")?;
        fs::write(repo_path.join("b.txt"), "b\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        // the directory is closed, so the range picks it and the file, not the file under it
        select_row(&mut state, "dir");
        state.collapse();
        state.toggle_visual();
        select_row(&mut state, "b.txt");
        state.toggle_visual();
        state.request_edit()?;
        assert_eq!(
            state.take_external_request(),
            Some(ExternalRequest::Editor(vec![repo_path.join("b.txt")], None)),
            "the directory was expanded"
        );
        Ok(())
    }

    #[test]
    fn test_visual_selection_of_files_follows_the_cursor_back(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
            fs::write(repo_path.join(name), "x\n")?;
        }
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let picked = |state: &LocalChangesState| {
            state.picked().names().map(String::from).collect::<Vec<_>>()
        };
        // e picked on its own first, kept by the selection after it
        select_row(&mut state, "e.txt");
        state.toggle_visual();
        state.toggle_visual();
        // moving back unpicks what the selection went over, like the commit list
        select_row(&mut state, "a.txt");
        state.toggle_visual();
        (0..3).for_each(|_| _ = state.navigate_files(UserEvent::NavigateDown));
        assert_eq!(
            picked(&state),
            ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]
        );
        (0..2).for_each(|_| _ = state.navigate_files(UserEvent::NavigateUp));
        assert_eq!(picked(&state), ["a.txt", "b.txt", "e.txt"]);
        state.toggle_visual();
        assert_eq!(picked(&state), ["a.txt", "b.txt", "e.txt"]);
        Ok(())
    }

    #[test]
    fn test_picked_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(repo_path.join(name), "x\n")?;
        }
        git.add(&["a.txt", "b.txt", "c.txt"]);
        git.commit("init", "2024-01-01");
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(repo_path.join(name), "x\nchanged\n")?;
        }
        fs::create_dir(repo_path.join("dir"))?;
        fs::write(repo_path.join("dir/u.txt"), "u\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        // pick a file and a directory, then stage both at once
        select_row(&mut state, "a.txt");
        state.toggle_visual();
        select_row(&mut state, "dir");
        state.toggle_visual();
        state.select()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), vec!["a.txt", "dir/u.txt"]);
        assert_eq!(paths(&state.changes.unstaged), vec!["b.txt", "c.txt"]);
        assert!(state.picked().is_empty());

        // a new visual selection keeps the files picked before it
        select_row(&mut state, "b.txt");
        state.toggle_visual();
        state.toggle_visual();
        select_row(&mut state, "c.txt");
        state.toggle_visual();
        state.toggle_visual();
        assert_eq!(
            state.picked().names().collect::<Vec<_>>(),
            ["b.txt", "c.txt"]
        );
        state.request_edit()?;
        assert_eq!(
            state.take_external_request(),
            Some(ExternalRequest::Editor(
                vec![repo_path.join("b.txt"), repo_path.join("c.txt"),],
                None
            ))
        );
        state.clear_picks();

        // enter opens the cursor row's diff only, even with files picked
        select_row(&mut state, "b.txt");
        state.toggle_visual();
        select_row(&mut state, "c.txt");
        state.toggle_visual();
        state.enter()?;
        assert!(state.is_diff_focused());
        assert_eq!(diff(&state).hunks.len(), 1);
        state.back();
        state.clear_picks();

        // discard the picked files only
        fs::write(repo_path.join("b.txt"), "x\nchanged\nagain\n")?;
        fs::write(repo_path.join("c.txt"), "x\nchanged\nagain\n")?;
        state.reload();
        state.load_stale_diff();
        state.clear_picks();
        select_row(&mut state, "b.txt");
        state.toggle_visual();
        state.toggle_visual();
        state.request_discard()?;
        assert_eq!(
            prompt(&state),
            Some("Discard the unstaged changes to 1 picked file".into())
        );
        confirm_and_run(&mut state)?;
        assert_eq!(paths(&state.changes.unstaged), vec!["c.txt"]);

        // unstage picked files
        state.focus_section(LocalChangesSection::Staged);
        select_row(&mut state, "a.txt");
        state.toggle_visual();
        state.toggle_visual();
        state.select()?;
        state.load_stale_diff();
        assert!(!paths(&state.changes.staged).contains(&"a.txt"));

        // esc: back from the diff, then the picked files, then the filter
        state.focus_section(LocalChangesSection::Unstaged);
        select_row(&mut state, "c.txt");
        state.toggle_visual();
        state.toggle_visual();
        type_query(&mut state, "txt");
        state.enter()?;
        assert!(state.back());
        assert!(!state.back());
        assert!(state.clear_picks());
        assert!(!state.clear_picks());
        assert!(state.clear_query(SearchOptions::default()));
        assert!(!state.clear_query(SearchOptions::default()));

        Ok(())
    }

    #[test]
    fn test_stash() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        for name in ["a.txt", "b.txt"] {
            fs::write(repo_path.join(name), "x\n")?;
        }
        git.add(&["a.txt", "b.txt"]);
        git.commit("init", "2024-01-01");
        for (key, value) in [("user.name", "Test"), ("user.email", "test@example.com")] {
            git_stdout(repo_path, &["config", key, value]);
        }

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert!(state.start_stash().is_err());

        // stash only the picked file
        fs::write(repo_path.join("a.txt"), "a\n")?;
        fs::write(repo_path.join("b.txt"), "b\n")?;
        fs::write(repo_path.join("u.txt"), "u\n")?;
        state.reload();
        state.load_stale_diff();
        select_row(&mut state, "a.txt");
        state.toggle_visual();
        state.toggle_visual();
        state.start_stash()?;
        // only the picked file starts checked
        let task = state.dialog().unwrap().command().unwrap()?;
        assert!(task.commands[0].to_string().ends_with("-- :(literal)a.txt"));
        let dialog = state.dialog_mut().unwrap();
        for c in "only a".chars() {
            dialog.handle_key(None, key(KeyCode::Char(c)));
        }
        confirm_and_run(&mut state)?;
        assert_eq!(paths(&state.changes.unstaged), vec!["b.txt", "u.txt"]);
        assert!(git_stdout(repo_path, &["stash", "list"]).contains("only a"));

        // cancelling stashes nothing
        state.start_stash()?;
        state.take_dialog();
        assert_eq!(paths(&state.changes.unstaged), vec!["b.txt", "u.txt"]);

        // without picks, everything is stashed, including untracked files
        state.start_stash()?;
        confirm_and_run(&mut state)?;
        assert!(state.changes.unstaged.is_empty());
        assert_eq!(git_stdout(repo_path, &["stash", "list"]).lines().count(), 2);

        Ok(())
    }

    // A repository stopped on a conflict while rebasing "feature" onto "master".
    fn conflicting_rebase(repo_path: &std::path::Path) -> GitRepository<'_> {
        let git = GitRepository::new(repo_path);
        git.init();
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            git_stdout(repo_path, &["config", key, value]);
        }
        fs::write(repo_path.join("a.txt"), "base\n").unwrap();
        git.add(&["a.txt"]);
        git.commit("base", "2024-01-01");
        git.checkout_b("feature");
        fs::write(repo_path.join("a.txt"), "feature\n").unwrap();
        git.add(&["a.txt"]);
        git.commit("feature change", "2024-01-02");
        git.checkout("master");
        fs::write(repo_path.join("a.txt"), "master\n").unwrap();
        git.add(&["a.txt"]);
        git.commit("master change", "2024-01-03");
        git.checkout("feature");
        git_stdout(repo_path, &["rebase", "master"]);
        git
    }

    #[test]
    fn test_rebase_skip() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = conflicting_rebase(repo_path);
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        // skipping drops the commit it stopped at, after confirming, and the rebase goes on
        state.request_skip();
        assert!(prompt(&state).is_some_and(|p| p.starts_with("Skip the commit the rebase")));
        confirm_and_run(&mut state)?;
        assert_eq!(state.repository.operation_in_progress(), None);
        assert_eq!(
            git_stdout(repo_path, &["log", "--format=%s", "-1"]),
            "master change"
        );
        Ok(())
    }

    #[test]
    fn test_rebase_continue() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = conflicting_rebase(repo_path);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(
            state.repository.operation_in_progress(),
            Some(Operation::Rebase)
        );
        assert_eq!(
            state.changes.unstaged[0].status,
            LocalChangeStatus::Conflicted
        );

        // m c continues, m s skips, while rebasing; continuing with the conflict unresolved fails
        // and keeps rebasing
        assert!(state.keys().takes(UserEvent::Continue) && state.keys().takes(UserEvent::Skip));
        state.continue_rebase();
        assert!(state.run_task().is_err());
        assert_eq!(
            state.repository.operation_in_progress(),
            Some(Operation::Rebase)
        );

        // resolved and staged, which offers the commit; continued instead
        resolve_and_stage(&mut state, repo_path);
        assert!(state.dialog().is_some_and(|d| d.commit_preview().is_some()));
        state.continue_rebase();
        state.run_task()?;
        assert_eq!(state.repository.operation_in_progress(), None);
        assert_eq!(
            git_stdout(repo_path, &["log", "--format=%s", "-2"]),
            "feature change\nmaster change"
        );

        // abort, continue and skip only work while rebasing
        for event in [UserEvent::Abort, UserEvent::Continue, UserEvent::Skip] {
            assert!(!state.keys().takes(event), "{event:?}");
        }
        Ok(())
    }

    // A rebase stopped on a conflict fills the message box with the commit's message and the files
    // that conflicted, and resolving the last conflict offers the commit going on with it.
    #[test]
    fn test_rebase_stop_fills_the_message_and_offers_the_commit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = conflicting_rebase(repo_path);
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(
            state.draft.message(),
            "feature change\n\nConflicts:\n  a.txt"
        );
        assert!(state.dialog().is_none());

        // resolved outside, loaded again as Ctrl-r does, then staged
        fs::write(repo_path.join("a.txt"), "resolved\n")?;
        state.reload_repository();
        assert!(state.dialog().is_none());
        select_row(&mut state, "a.txt");
        state.select()?;
        state.load_stale_diff();
        let preview = state.dialog().and_then(GitDialog::commit_preview);
        assert_eq!(preview.map(|p| p.subject.as_str()), Some("feature change"));
        confirm_and_run(&mut state)?;
        assert_eq!(state.repository.operation_in_progress(), None);
        assert_eq!(
            git_stdout(repo_path, &["log", "-1", "--format=%B"]),
            "feature change\n\nConflicts:\n  a.txt"
        );
        Ok(())
    }

    // Two commits conflicting, the first resolved and continued outside the app: the box takes the
    // message of the next stop, unless it was edited; skipping to a stop to edit offers no commit.
    #[test]
    fn test_rebase_next_stop_refills_the_message() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            git_stdout(repo_path, &["config", key, value]);
        }
        fs::write(repo_path.join("a.txt"), "base\n")?;
        fs::write(repo_path.join("b.txt"), "base\n")?;
        git.add(&["a.txt", "b.txt"]);
        git.commit("base", "2024-01-01");
        git.checkout_b("feature");
        for (name, file, date) in [
            ("first", "a.txt", "2024-01-02"),
            ("second", "b.txt", "2024-01-03"),
            ("third", "c.txt", "2024-01-04"),
        ] {
            fs::write(repo_path.join(file), "feature\n")?;
            git.add(&[file]);
            git.commit(name, date);
        }
        git.checkout("master");
        fs::write(repo_path.join("a.txt"), "master\n")?;
        fs::write(repo_path.join("b.txt"), "master\n")?;
        git.add(&["a.txt", "b.txt"]);
        git.commit("master change", "2024-01-05");
        git.checkout("feature");
        let run = |args: &[&str]| {
            crate::git::git_command()
                .args(args)
                .env("GIT_EDITOR", "true")
                .env("GIT_SEQUENCE_EDITOR", "sed -i 3s/^pick/edit/")
                .current_dir(repo_path)
                .status()
                .unwrap()
        };
        run(&["rebase", "-q", "-i", "master"]);
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(state.draft.message(), "first\n\nConflicts:\n  a.txt");

        fs::write(repo_path.join("a.txt"), "resolved\n")?;
        run(&["add", "a.txt"]);
        // stopped again, on the second
        assert!(!run(&["rebase", "--continue"]).success());
        state.reload_repository();
        assert_eq!(state.draft.message(), "second\n\nConflicts:\n  b.txt");
        assert!(state.dialog().is_none());

        // skipping the second stops to edit the third, which isn't offered as resolved; the edited
        // message is kept, under the third's, for when amending stops
        state.draft.set_message("mine");
        // the files loading again, as the app does once the skip is done
        assert!(run(&["rebase", "--skip"]).success());
        state.reload();
        state.load_stale_diff();
        assert!(state.editing_commit());
        assert!(state.dialog().is_none());
        let amend = state.draft.amend.as_ref().unwrap();
        assert_eq!(amend.message_before.0.text(), "mine");
        Ok(())
    }

    #[test]
    fn test_focus_keys_never_continue() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = conflicting_rebase(repo_path);
        fs::write(repo_path.join("a.txt"), "resolved\n")?;
        git_stdout(repo_path, &["add", "a.txt"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert!(state.changes.unstaged.is_empty());

        // right from the empty unstaged files, and up from the message, only move the focus
        assert!(state.move_focus(Direction::Right)?);
        assert!(state.is_commit_focused());
        assert!(state.move_focus(Direction::Up)?);
        assert!(state.take_request().is_none());
        Ok(())
    }

    #[test]
    fn test_rebase_abort() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = conflicting_rebase(repo_path);
        let feature_before = git_stdout(repo_path, &["rev-parse", "feature"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);

        state.request_abort();
        assert_eq!(
            prompt(&state),
            Some("Abort the rebase and go back to where it started".into())
        );
        // cancelling keeps rebasing
        state.take_dialog();
        assert_eq!(
            state.repository.operation_in_progress(),
            Some(Operation::Rebase)
        );

        state.request_abort();
        confirm_and_run(&mut state)?;
        assert_eq!(state.repository.operation_in_progress(), None);
        assert!(state.changes.unstaged.is_empty());
        assert_eq!(
            git_stdout(repo_path, &["rev-parse", "HEAD"]),
            feature_before
        );
        Ok(())
    }

    // A repository with "feature" and "master" changing a.txt differently, on master.
    fn diverged_branches(repo_path: &std::path::Path) -> GitRepository<'_> {
        let git = GitRepository::new(repo_path);
        git.init();
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            git_stdout(repo_path, &["config", key, value]);
        }
        fs::write(repo_path.join("a.txt"), "base\n").unwrap();
        git.add(&["a.txt"]);
        git.commit("base", "2024-01-01");
        git.checkout_b("feature");
        fs::write(repo_path.join("a.txt"), "feature\n").unwrap();
        git.add(&["a.txt"]);
        git.commit("feature change", "2024-01-02");
        fs::write(repo_path.join("b.txt"), "b\n").unwrap();
        git.add(&["b.txt"]);
        git.commit("feature second", "2024-01-03");
        git.checkout("master");
        fs::write(repo_path.join("a.txt"), "master\n").unwrap();
        git.add(&["a.txt"]);
        git.commit("master change", "2024-01-04");
        git
    }

    // edited without markers, then staged with space
    fn resolve_and_stage(state: &mut LocalChangesState, repo_path: &std::path::Path) {
        fs::write(repo_path.join("a.txt"), "resolved\n").unwrap();
        state.reload();
        state.load_stale_diff();
        select_row(state, "a.txt");
        state.select().unwrap();
        state.load_stale_diff();
        assert!(state.changes.staged.iter().any(|f| f.path == "a.txt"));
    }

    #[test]
    fn test_reload_if_changed() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), numbered_lines(30))?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        fs::write(
            repo_path.join("a.txt"),
            numbered_lines(30).replace("line 2\n", "two\n"),
        )?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        state.pane.scroll_state().scroll(3);
        // as loaded in the background
        let files = || FilesSnapshot::load(repo_path, repository.git_files()).unwrap();

        // nothing changed: the diff stays scrolled
        state.reload_if_changed(files());
        assert_eq!(state.pane.scroll_state().offset, 3);

        // the file changed, still modified: the diff is loaded again
        fs::write(
            repo_path.join("a.txt"),
            numbered_lines(30).replace("line 3\n", "three\n"),
        )?;
        state.reload_if_changed(files());
        state.load_stale_diff();
        assert_eq!(state.pane.scroll_state().offset, 0);
        assert!(diff(&state).raw.contains("+three"));

        // loaded before the page staged the file, it would show it unstaged again: dropped
        let before = files();
        state.select()?;
        state.load_stale_diff();
        assert!(state.changes.unstaged.is_empty());
        state.reload_if_changed(before);
        assert!(state.changes.unstaged.is_empty());
        Ok(())
    }

    #[test]
    fn test_nested_repository() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        let nested = repo_path.join("nested");
        fs::create_dir(&nested)?;
        GitRepository::new(&nested).init();
        fs::write(nested.join("n.txt"), "n\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        // listed by git as `nested/`, a row named after it, not an empty name under it
        let rows: Vec<String> = state.rows().iter().map(|r| r.name.to_string()).collect();
        assert_eq!(rows, vec!["/", "nested"]);
        // `clean -f` would skip it, saying it discarded it
        select_row(&mut state, "nested");
        let err = state.request_discard().unwrap_err();
        assert!(err.contains("repository of its own"), "{err}");
        assert!(nested.join("n.txt").exists());
        Ok(())
    }

    // `status.showUntrackedFiles`: "normal" lists a folder of untracked files as one, shown by what
    // is in it, staged and discarded whole; "no" lists none, and stashing leaves them alone.
    #[test]
    fn test_untracked_files_follow_config() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a"), "a\n")?;
        git.add(&["a"]);
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("a"), "b\n")?;
        fs::create_dir(repo_path.join("new"))?;
        fs::write(repo_path.join("new/x"), "x\n")?;
        fs::write(repo_path.join("new/y"), "y\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let listed = |setting: Option<&str>| {
            if let Some(setting) = setting {
                git_stdout(repo_path, &["config", "status.showUntrackedFiles", setting]);
            }
            let changes = repository.local_changes();
            let files = changes.unstaged.iter().map(|f| f.path.to_string());
            files.collect::<Vec<_>>()
        };
        assert_eq!(listed(None), ["a", "new/x", "new/y"]);
        assert_eq!(listed(Some("normal")), ["a", "new/"]);
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;

        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "new");
        let diff = state.diff_work().run(&Cancel::default());
        assert!(diff.ends_with("new/x\nnew/y\n"), "{diff}");
        state.select()?;
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), ["new/x", "new/y"]);
        git_stdout(repo_path, &["reset", "-q"]);
        for command in repository.discard_commands(&[], &["new/"], &[])? {
            let args: Vec<&str> = std::iter::once("clean")
                .chain(command.args.iter().map(String::as_str))
                .collect();
            git_stdout(repo_path, &args);
        }
        assert!(!repo_path.join("new").exists());

        // a file named .git doesn't make a folder a repository: git says what it is
        fs::create_dir(repo_path.join("new"))?;
        fs::write(repo_path.join("new/.git"), "no repository\n")?;
        fs::write(repo_path.join("new/x"), "x\n")?;
        let mut state = LocalChangesState::load(&repository);
        state.reload();
        state.load_stale_diff();
        select_row(&mut state, "new");
        let diff = state.diff_work().run(&Cancel::default());
        assert!(diff.ends_with("new/x\n"), "{diff}");
        assert!(repository.discard_commands(&[], &["new/"], &[]).is_ok());
        fs::remove_dir_all(repo_path.join("new"))?;

        fs::write(repo_path.join("hidden"), "h\n")?;
        assert_eq!(listed(Some("no")), ["a"]);
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        state.start_stash()?;
        let Some(Request::Dialog(dialog)) = &state.request else {
            panic!("no popup")
        };
        let task = dialog.command().unwrap()?;
        crate::git::run_task(repo_path, &task)?;
        assert!(repo_path.join("hidden").exists());
        assert_eq!(fs::read_to_string(repo_path.join("a"))?, "a\n");
        // stashed around a checkout too
        fs::write(repo_path.join("a"), "b\n")?;
        let task = GitTask {
            commands: vec![GitCommand::Checkout.args(["--detach"])],
            stash: true,
            ..Default::default()
        };
        let before = fs::metadata(repo_path.join("hidden"))?.modified()?;
        crate::git::run_task(repo_path, &task)?;
        let after = fs::metadata(repo_path.join("hidden"))?.modified()?;
        assert_eq!(before, after);
        Ok(())
    }

    // The message starts from `commit.template`, which isn't committed as it is; its comment lines
    // are left out, but not a line typed that starts like one.
    #[test]
    fn test_message_starts_from_the_template() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("tpl"), "\n# Why, not how\nTicket: \n")?;
        git_stdout(repo_path, &["config", "commit.template", "tpl"]);
        git_stdout(repo_path, &["add", "tpl"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(state.draft.summary.text(), "");
        assert_eq!(state.draft.description.text(), "# Why, not how\nTicket: ");
        assert_eq!(state.draft.clone().typed_message(), None);
        // types instead of committing it
        state.commit()?;
        assert!(matches!(state.focus(), Focus::Typing(CommitField::Summary)));
        assert!(state.request.is_none());
        for c in "#12 fix".chars() {
            state.handle_text_key(KeyEvent::from(KeyCode::Char(c)));
        }
        state.handle_text_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(state.draft.message(), "#12 fix\n\nTicket:");
        state.commit()?;
        crate::git::run_task(repo_path, &state.commit_task()?)?;
        let message = git_stdout(repo_path, &["log", "-1", "--format=%B"]);
        assert_eq!(message.trim(), "#12 fix\n\nTicket:");
        // the next one starts from it again
        state.clear_draft();
        state.reload();
        state.load_stale_diff();
        assert_eq!(state.draft.description.text(), "# Why, not how\nTicket: ");
        // one filling the summary isn't committed as it is either
        fs::write(repo_path.join("tpl"), "Ticket: \n")?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        git_stdout(repo_path, &["add", "tpl"]);
        state.reload();
        state.load_stale_diff();
        assert_eq!(state.draft.summary.text(), "Ticket: ");
        state.commit()?;
        assert!(matches!(state.focus(), Focus::Typing(CommitField::Summary)));
        assert!(state.request.is_none());
        fs::write(repo_path.join("tpl"), "\n# Why, not how\nTicket: \n")?;
        // git keeps the comments with this
        git_stdout(repo_path, &["config", "commit.cleanup", "whitespace"]);
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let state = LocalChangesState::load(&repository);
        assert_eq!(state.draft.message(), "\n\n# Why, not how\nTicket:");
        Ok(())
    }

    #[test]
    fn test_discard_conflicted() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        fs::write(repo_path.join("c.txt"), "c\n")?;
        git_stdout(repo_path, &["add", "c.txt"]);
        git_stdout(repo_path, &["commit", "-m", "c"]);
        git_stdout(repo_path, &["merge", "feature"]);
        fs::write(repo_path.join("c.txt"), "changed\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        // all files: the conflicted a.txt goes back to HEAD, the others are discarded too
        state.request_discard()?;
        assert_eq!(
            prompt(&state),
            Some("Discard the unstaged changes to all files".into())
        );
        confirm_and_run(&mut state)?;
        assert_eq!(fs::read_to_string(repo_path.join("a.txt"))?, "master\n");
        assert_eq!(fs::read_to_string(repo_path.join("c.txt"))?, "c\n");
        assert!(state.changes.unstaged.is_empty());
        Ok(())
    }

    // A conflicted file HEAD doesn't have, deleted there and changed on the other side, has
    // nothing to go back to: discarding it deletes it, as lazygit does, and leaves no change.
    #[test]
    fn test_discard_conflicted_file_head_lacks() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["rm", "-q", "a.txt"]);
        git_stdout(repo_path, &["commit", "-q", "-m", "master removes a"]);
        git_stdout(repo_path, &["merge", "feature"]);
        let status = || git_stdout(repo_path, &["status", "--porcelain", "a.txt"]);
        assert_eq!(status(), "DU a.txt");

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        state.request_discard()?;
        confirm_and_run(&mut state)?;
        assert!(!repo_path.join("a.txt").exists());
        assert_eq!(status(), "");
        Ok(())
    }

    #[test]
    fn test_merge_conflict() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["merge", "feature"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(
            state.repository.operation_in_progress(),
            Some(Operation::Merge)
        );
        // git's message, without its comment lines
        // the conflicted files in the description
        assert_eq!(state.draft.summary.text(), "Merge branch 'feature'");
        assert_eq!(state.draft.description.text(), "Conflicts:\n  a.txt");
        assert!(state.toggle_amend().is_err());
        // also when the page opens from a snapshot; once cleared, it stays so
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let restored = LocalChangesState::restore(
            &repository,
            crate::test_support::ui::test_ctx(),
            Some(Default::default()),
            Sender::unheard(),
        );
        assert_eq!(restored.draft.summary.text(), "Merge branch 'feature'");
        state.draft.set_message("");
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let restored = LocalChangesState::restore(
            &repository,
            crate::test_support::ui::test_ctx(),
            Some(state.snapshot()),
            Sender::unheard(),
        );
        assert_eq!(restored.draft.message(), "");
        state.draft.set_message("Merge branch 'feature'");
        // a merge is finished by committing, with no commit to skip
        assert!(state.keys().takes(UserEvent::Abort));
        assert!(!state.keys().takes(UserEvent::Continue) && !state.keys().takes(UserEvent::Skip));

        resolve_and_stage(&mut state, repo_path);
        state.commit()?;
        confirm_and_run(&mut state)?;
        assert_eq!(state.repository.operation_in_progress(), None);
        // a merge commit, with both parents
        let parents = git_stdout(repo_path, &["log", "-1", "--format=%p"]);
        assert_eq!(parents.split(' ').count(), 2);
        assert!(git_stdout(repo_path, &["log", "-1", "--format=%s"]).starts_with("Merge branch"));

        // a new merge, aborted
        git_stdout(repo_path, &["reset", "--hard", "HEAD^"]);
        git_stdout(repo_path, &["merge", "feature"]);
        let before = git_stdout(repo_path, &["rev-parse", "HEAD"]);
        state.reload_repository();
        state.request_abort();
        assert_eq!(
            prompt(&state),
            Some("Abort the merge and go back to where it started".into())
        );
        confirm_and_run(&mut state)?;
        assert_eq!(state.repository.operation_in_progress(), None);
        assert_eq!(git_stdout(repo_path, &["rev-parse", "HEAD"]), before);
        // its message goes with it, it would be committed for the next commit
        assert_eq!(state.draft.message(), "");

        // but not once edited
        git_stdout(repo_path, &["merge", "feature"]);
        state.reload();
        state.load_stale_diff();
        state.draft.set_message("my own");
        git_stdout(repo_path, &["merge", "--abort"]);
        state.reload();
        state.load_stale_diff();
        assert_eq!(state.draft.message(), "my own");
        Ok(())
    }

    #[test]
    fn test_cherry_pick_sequence() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        // the first commit conflicts, the second follows once it is committed
        git_stdout(repo_path, &["cherry-pick", "feature~1", "feature"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(
            state.repository.operation_in_progress(),
            Some(Operation::CherryPick)
        );
        assert_eq!(
            state.draft.message(),
            "feature change\n\nConflicts:\n  a.txt"
        );

        resolve_and_stage(&mut state, repo_path);
        state.commit()?;
        confirm_and_run(&mut state)?;
        assert_eq!(state.repository.operation_in_progress(), None);
        assert_eq!(
            git_stdout(repo_path, &["log", "--format=%s", "-3"]),
            "feature second\nfeature change\nmaster change"
        );
        Ok(())
    }

    #[test]
    fn test_revert_abort() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = diverged_branches(repo_path);
        // reverting the base change of a.txt conflicts with master's change
        git.checkout("feature");
        fs::write(repo_path.join("a.txt"), "feature again\n")?;
        git.add(&["a.txt"]);
        git.commit("feature again", "2024-01-05");
        git_stdout(repo_path, &["revert", "--no-edit", "HEAD~2"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(
            state.repository.operation_in_progress(),
            Some(Operation::Revert)
        );
        assert!(state
            .draft
            .message()
            .starts_with("Revert \"feature change\""));

        state.request_abort();
        confirm_and_run(&mut state)?;
        assert_eq!(state.repository.operation_in_progress(), None);
        assert!(!state.keys().takes(UserEvent::Abort));
        Ok(())
    }

    #[test]
    fn test_conflict_panel_of_a_rebase_with_the_ancestor() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["config", "merge.conflictStyle", "diff3"]);
        git_stdout(repo_path, &["checkout", "--quiet", "feature"]);
        git_stdout(repo_path, &["rebase", "master"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        render_local_changes(
            &crate::test_support::ui::test_ctx(),
            true,
            area,
            &mut buf,
            &mut state,
        );
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        // the rebase's sides named for what they are, the ancestor between them
        for title in ["╭ Rebasing onto", "╭ Base", "╭ Your commit"] {
            assert!(rows.iter().any(|r| r.contains(title)), "{title}: {rows:#?}");
        }
        assert!(rows.iter().any(|r| r.contains(" base ")), "{rows:#?}");
        Ok(())
    }

    // `git status` failing after a change, like on a broken index, says so and leaves the files
    // shown as they are: they were emptied, the error left out.
    #[test]
    fn test_status_failing_after_a_change_keeps_the_files() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        fs::write(repo_path.join("a.txt"), "1\n")?;
        git.add(&["a.txt"]);
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("a.txt"), "2\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(state.change_count, 1);
        let index = repo_path.join(".git/index");
        let (tx, told) = Sender::channel();
        state.tx = tx;
        state.change_files(
            move |_| fs::write(&index, "broken").map_err(|e| e.to_string()),
            AfterChange::Nothing,
        );
        state.load_stale_diff();
        let err = told.try_iter().find_map(|event| match event {
            AppEvent::NotifyError(err) => Some(err),
            _ => None,
        });
        assert!(
            err.as_ref().is_some_and(|err| err.contains("index")),
            "{err:?}"
        );
        assert_eq!(state.change_count, 1);
        assert_eq!(state.changes.unstaged[0].path, "a.txt");
        Ok(())
    }

    // A file changed outside the app, not the one shown, threw the focus out of the conflict panel
    // and set its choice back to the first.
    #[test]
    fn test_conflict_panel_stays_as_it_is_on_a_change_outside(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["merge", "feature"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        state.enter()?;
        state.move_conflict_item(Direction::Right);
        assert!(state.is_conflict_focused());
        fs::write(repo_path.join("other.txt"), "x\n")?;
        let files = FilesSnapshot::load(repo_path, repository.git_files()).unwrap();
        assert!(state.reload_if_changed(files));
        state.load_stale_diff();
        assert!(state.is_conflict_focused());
        assert_eq!(
            state.conflict().map(|c| c.item()),
            Some(ConflictItem::Incoming)
        );
        Ok(())
    }

    // A file changed outside the app ended a visual selection of the files, though they were the
    // same rows; other rows keep it going from where it started.
    #[test]
    fn test_visual_selection_stays_on_a_change_outside() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        for file in ["a.txt", "b.txt"] {
            fs::write(repo_path.join(file), "1\n")?;
        }
        git.add(&["a.txt", "b.txt"]);
        git.commit("init", "2024-01-01");
        for file in ["a.txt", "b.txt"] {
            fs::write(repo_path.join(file), "2\n")?;
        }

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        state.toggle_visual();
        let files = || FilesSnapshot::load(repo_path, repository.git_files()).unwrap();
        // the same files, one changed again
        fs::write(repo_path.join("b.txt"), "3\n")?;
        assert!(state.reload_if_changed(files()));
        assert!(state.is_visual());
        // and still picks as it moves: the picks' half of it was cleared
        state.step(Step::Next);
        assert_eq!(state.picked_paths(), ["a.txt", "b.txt"]);
        state.step(Step::Prev);
        assert_eq!(state.picked_paths(), ["a.txt"]);
        // another file: the rows change, the selection goes on from a, keeping what it picked
        fs::write(repo_path.join("c.txt"), "new\n")?;
        assert!(state.reload_if_changed(files()));
        assert!(state.is_visual());
        state.step(Step::Next);
        state.step(Step::Next);
        assert_eq!(state.picked_paths(), ["a.txt", "b.txt", "c.txt"]);
        Ok(())
    }

    // The files look focused only while they have the focus, as every panel: their title stayed
    // lit with the conflict panel focused, and their bar bright with the conflict panel or the
    // diff focused, which the details dim.
    #[test]
    fn test_files_look_focused_only_with_the_focus() -> Result<(), Box<dyn std::error::Error>> {
        let theme = crate::test_support::ui::test_ctx().color_theme.clone();
        // the style of the files' title and of their bar, at the row of `file`
        let looks = |state: &mut LocalChangesState, file: &str| {
            let area = Rect::new(0, 0, 120, 30);
            let mut buf = Buffer::empty(area);
            render_local_changes(
                &crate::test_support::ui::test_ctx(),
                true,
                area,
                &mut buf,
                state,
            );
            let row =
                |y: u16| -> String { (0..area.width).map(|x| buf[(x, y)].symbol()).collect() };
            // in a panel's row, `│` first, or in a title
            let at = |text: &str, in_row: bool| {
                (0..area.height).find_map(|y| {
                    let line = row(y);
                    let i = line
                        .find(text)
                        .filter(|_| line.starts_with('│') == in_row)?;
                    Some((line[..i].chars().count() as u16, y))
                })
            };
            let (x, y) = at("[1] Unstaged", false).unwrap();
            let title = buf[(x, y)].fg == theme.panel_title_focused_fg;
            let (x, y) = at(file, true).unwrap();
            let bar = (0..x)
                .find(|&b| buf[(b, y)].symbol() == "▌")
                .map(|b| buf[(b, y)].fg);
            (title, bar == Some(theme.highlight_fg))
        };

        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["merge", "feature"]);
        fs::write(repo_path.join("new.txt"), "new\n")?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        assert_eq!(
            looks(&mut state, "a.txt"),
            (true, true),
            "the files focused"
        );
        state.enter()?;
        assert!(state.is_conflict_focused());
        assert_eq!(
            looks(&mut state, "a.txt"),
            (false, false),
            "the conflict focused"
        );
        state.back();
        select_row(&mut state, "new.txt");
        state.enter()?;
        assert!(state.is_diff_focused());
        assert_eq!(
            looks(&mut state, "new.txt"),
            (false, false),
            "the diff focused"
        );
        Ok(())
    }

    #[test]
    fn test_conflict_panel() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["merge", "feature"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");

        // the conflicted file shows both sides instead of its diff
        let conflict = state.conflict().unwrap().view.sides().unwrap();
        assert_eq!(
            (conflict.ours_label.as_str(), conflict.theirs_label.as_str()),
            ("HEAD", "feature")
        );
        let texts = |rows: &[crate::widget::conflict::ConflictRow]| {
            rows.iter().map(|row| row.text.clone()).collect::<Vec<_>>()
        };
        assert_eq!(texts(&conflict.ours), ["── conflict 1 of 1 ──", "master"]);
        assert_eq!(
            texts(&conflict.theirs),
            ["── conflict 1 of 1 ──", "feature"]
        );
        // drawn as panels, their text a column off the border
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        render_local_changes(
            &crate::test_support::ui::test_ctx(),
            true,
            area,
            &mut buf,
            &mut state,
        );
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert!(
            rows.iter().any(|r| r.contains("╭ Current branch  HEAD ")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|r| r.contains("╭ Merging in  feature ")),
            "{rows:#?}"
        );
        // the line number of the file in the working tree, then the line
        assert!(rows.iter().any(|r| r.contains("│ 2 master ")), "{rows:#?}");
        // and what Enter does
        assert!(
            rows.iter()
                .any(|r| r.contains("Enter to keep a side for the whole file")),
            "{rows:#?}"
        );
        // named as it is bound, like the hints on the sides and tools
        let mut ctx = crate::test_support::ui::test_ctx();
        let custom: crate::keybind::KeyBind = toml::from_str("confirm = [\"z\"]").unwrap();
        Rc::get_mut(&mut ctx).unwrap().keybind = crate::keybind::KeyBind::new(Some(custom));
        let mut buf = Buffer::empty(area);
        render_local_changes(&ctx, true, area, &mut buf, &mut state);
        let rebound = (0..area.height).map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        });
        assert!(
            rebound
                .into_iter()
                .any(|r| r.contains("Z to keep a side for the whole file")),
            "{rows:#?}"
        );

        // the tools ask the view to run them, with space; enter only went into the panel
        state.enter()?;
        assert!(state.is_conflict_focused());
        assert!(state.keys().takes(UserEvent::Select));
        assert!(!state.keys().takes(UserEvent::Confirm));
        state.move_conflict_item(Direction::Down);
        state.select()?;
        state.load_stale_diff();
        assert_eq!(
            state.take_external_request(),
            Some(ExternalRequest::MergeTool("a.txt".into()))
        );
        state.move_conflict_item(Direction::Down);
        state.select()?;
        state.load_stale_diff();
        let toplevel = state.toplevel().to_path_buf();
        assert_eq!(
            state.take_external_request(),
            Some(ExternalRequest::Editor(vec![toplevel.join("a.txt")], None))
        );

        // esc goes back to the files
        assert!(state.back());
        assert!(!state.is_conflict_focused());

        // e opens the file in the editor from the files too
        state.request_edit()?;
        assert_eq!(
            state.take_external_request(),
            Some(ExternalRequest::Editor(vec![toplevel.join("a.txt")], None))
        );
        select_row(&mut state, ROOT_PATH);
        assert!(state.request_edit().is_err());
        select_row(&mut state, "a.txt");

        // picking a side resolves the file with it
        state.enter()?;
        state.move_conflict_item(Direction::Right);
        state.select()?;
        state.load_stale_diff();
        assert_eq!(fs::read_to_string(repo_path.join("a.txt"))?, "feature\n");
        assert!(state.changes.unstaged.is_empty());
        assert!(state.conflict().is_none());
        assert_eq!(
            state.repository.operation_in_progress(),
            Some(Operation::Merge)
        );
        Ok(())
    }

    #[test]
    fn test_space_on_conflicted_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["merge", "feature"]);
        fs::write(repo_path.join("new.txt"), "new\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        let staged =
            |state: &LocalChangesState| state.changes.staged.iter().any(|f| f.path == "a.txt");
        // like lazygit, never staged with its markers: space on it opens the conflict panel
        select_row(&mut state, "a.txt");
        state.select()?;
        state.load_stale_diff();
        assert!(state.is_conflict_focused());
        assert!(!staged(&state));
        assert!(state.back());
        // nor with the other files of a directory
        select_row(&mut state, ROOT_PATH);
        let (tx, told) = Sender::channel();
        state.tx = tx;
        state.select()?;
        state.load_stale_diff();
        assert!(told
            .try_iter()
            .any(|e| matches!(e, AppEvent::NotifyError(_))));
        assert!(!staged(&state));
        assert!(!state.changes.staged.iter().any(|f| f.path == "new.txt"));

        // resolved in the editor, no markers left: loading the files again, also making the page
        // again as after the editor, doesn't stage it, which takes the index's lock and did on a
        // reload in the background, see `resolved_conflicts`
        fs::write(repo_path.join("a.txt"), "resolved\n")?;
        let mut state = LocalChangesState::load(&repository);
        state.reload();
        state.load_stale_diff();
        assert!(!staged(&state));
        // the conflict panel says so, offering to stage it rather than to keep a side, which would
        // undo the edit, nor the merge tool
        select_row(&mut state, "a.txt");
        state.enter()?;
        assert_eq!(state.conflict().unwrap().item(), ConflictItem::Stage);
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        render_local_changes(&test_ctx(), true, area, &mut buf, &mut state);
        let text: Vec<String> = (0..area.height)
            .map(|y| crate::test_support::ui::row_text(&buf, y))
            .collect();
        for shown in ["No conflict markers left", "Stage it", "Open in editor"] {
            assert!(text.iter().any(|row| row.contains(shown)), "{shown}");
        }
        assert!(!text.iter().any(|row| row.contains("merge tool")));
        // muted like every panel's placeholder
        let note = "No conflict markers left";
        let y = crate::test_support::ui::find_row(&buf, note);
        let x = crate::test_support::ui::column_of(&buf, y, note);
        assert_eq!(buf[(x, y)].fg, test_ctx().color_theme.muted_fg);
        state.move_conflict_item(Direction::Right);
        assert_eq!(state.conflict().unwrap().item(), ConflictItem::Stage);
        state.move_conflict_item(Direction::Down);
        assert_eq!(state.conflict().unwrap().item(), ConflictItem::Editor);
        state.move_conflict_item(Direction::Up);
        state.select()?;
        state.load_stale_diff();
        assert!(staged(&state));

        // conflicted again, its panel on keeping a side: once resolved by hand, a reload doesn't keep
        // that, which would undo the edit
        git_stdout(repo_path, &["reset", "-q", "--", "a.txt"]);
        git_stdout(repo_path, &["checkout", "-q", "-m", "--", "a.txt"]);
        state.reload();
        state.load_stale_diff();
        select_row(&mut state, "a.txt");
        state.enter()?;
        assert_eq!(state.conflict().unwrap().item(), ConflictItem::Existing);
        fs::write(repo_path.join("a.txt"), "resolved\n")?;
        state.reload();
        state.load_stale_diff();
        assert!(state.is_conflict_focused());
        assert_eq!(state.conflict().unwrap().item(), ConflictItem::Stage);
        state.select()?;
        state.load_stale_diff();
        assert!(staged(&state));
        assert_eq!(fs::read_to_string(repo_path.join("a.txt"))?, "resolved\n");

        // conflicted again: space on the file stages it once resolved, the key bar saying so, and on
        // a directory, with the other files, once each conflict in it is
        let conflicted_again = |state: &mut LocalChangesState| {
            git_stdout(repo_path, &["reset", "-q", "--", "a.txt"]);
            git_stdout(repo_path, &["checkout", "-q", "-m", "--", "a.txt"]);
            fs::write(repo_path.join("a.txt"), "resolved\n").unwrap();
            state.reload();
            state.load_stale_diff();
            assert!(!staged(state));
        };
        conflicted_again(&mut state);
        select_row(&mut state, "a.txt");
        let hints: Vec<String> = state.keys().hints().into_iter().map(|(_, s)| s).collect();
        // space stages it, enter still goes into its panel
        assert_eq!(hints[..2], ["stage", "resolve"], "{hints:?}");
        state.select()?;
        state.load_stale_diff();
        assert!(staged(&state) && !state.is_conflict_focused());
        conflicted_again(&mut state);
        select_row(&mut state, ROOT_PATH);
        state.select()?;
        state.load_stale_diff();
        assert!(staged(&state));
        assert!(state.changes.staged.iter().any(|f| f.path == "new.txt"));
        Ok(())
    }

    // Space on picked files with a conflict still holding its markers is refused on the thread
    // staging them, as the app runs it, keeping the picks to stage them once resolved.
    #[test]
    fn test_refused_staging_keeps_the_picks() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["merge", "feature"]);
        fs::write(repo_path.join("new.txt"), "new\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let ec = crate::event::EventController::without_terminal();
        let mut state = LocalChangesState::restore(&repository, test_ctx(), None, ec.sender());
        state.load_stale_diff();
        select_row(&mut state, "a.txt");
        state.toggle_visual();
        state.step(Step::Next);
        assert_eq!(state.picked_paths(), ["a.txt", "new.txt"]);
        state.select()?;
        state.load_stale_diff();
        assert_eq!(state.picked_paths(), ["a.txt", "new.txt"]);
        // b.txt staged by the merge
        assert_eq!(paths(&state.changes.staged), ["b.txt"]);
        // resolved by hand: staged, the picks cleared once they are
        fs::write(repo_path.join("a.txt"), "resolved\n")?;
        state.select()?;
        state.load_stale_diff();
        assert!(state.picked_paths().is_empty());
        assert_eq!(paths(&state.changes.staged), ["a.txt", "b.txt", "new.txt"]);
        Ok(())
    }

    // A conflict git has that the page didn't load yet, like of a merge started in a terminal since,
    // isn't staged with its markers by space on a directory: git is asked when staging.
    #[test]
    fn test_conflict_not_loaded_yet_isnt_staged() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        fs::write(repo_path.join("new.txt"), "new\n")?;
        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        git_stdout(repo_path, &["merge", "feature"]);
        assert!(!git_stdout(repo_path, &["ls-files", "-u"]).is_empty());
        select_row(&mut state, ROOT_PATH);
        let (tx, told) = Sender::channel();
        state.tx = tx;
        state.select()?;
        state.load_stale_diff();
        assert!(told
            .try_iter()
            .any(|e| matches!(e, AppEvent::NotifyError(_))));
        assert!(!git_stdout(repo_path, &["ls-files", "-u"]).is_empty());
        Ok(())
    }

    #[test]
    fn test_conflict_of_a_submodule() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (inner, repo_path) = (dir.path().join("inner"), dir.path().join("repo"));
        fs::create_dir_all(&inner)?;
        fs::create_dir_all(&repo_path)?;
        let inner_repo = GitRepository::new(&inner);
        inner_repo.init();
        // commits on two branches, which git can't fast-forward one to the other
        inner_repo.commit("c1", "2024-01-01");
        inner_repo.checkout_b("side");
        inner_repo.commit("c2 side", "2024-01-02");
        inner_repo.checkout("master");
        inner_repo.commit("c3 master", "2024-01-03");
        let hash = |rev: &str| git_stdout(&inner, &["rev-parse", rev]).trim().to_string();
        let gitlink = |rev: &str| {
            let info = format!("160000,{},sub", hash(rev));
            git_stdout(&repo_path, &["update-index", "--add", "--cacheinfo", &info]);
        };
        let git = GitRepository::new(&repo_path);
        git.init();
        git_stdout(&repo_path, &["clone", "-q", "../inner", "sub"]);
        gitlink("master~1");
        git.commit("base", "2024-01-01");
        git.checkout_b("incoming");
        gitlink("side");
        git.commit("incoming", "2024-01-02");
        git.checkout("master");
        gitlink("master");
        git.commit("existing", "2024-01-03");
        git_stdout(&repo_path, &["merge", "incoming"]);

        let repository = Repository::load(&repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "sub");
        // the conflict is shown, not the submodule's commits; enter goes into its sides
        let texts = |rows: &[crate::widget::conflict::ConflictRow]| {
            rows.iter().map(|row| row.text.clone()).collect::<Vec<_>>()
        };
        let view = state.conflict().unwrap().view.sides().unwrap();
        let short = |rev: &str| hash(rev)[..7].to_string();
        let at = |rev: &str, subject: &str| vec![format!("Submodule at {} {subject}", short(rev))];
        assert_eq!(texts(&view.ours), at("master", "c3 master"));
        assert_eq!(texts(&view.theirs), at("side", "c2 side"));
        state.enter()?;
        assert!(state.is_conflict_focused());
        assert!(state.keys().takes(UserEvent::Select));
        // a directory, no file to edit: the tools end at the merge tool
        state.move_conflict_item(Direction::Down);
        state.move_conflict_item(Direction::Down);
        assert_eq!(state.conflict().unwrap().item(), ConflictItem::MergeTool);
        Ok(())
    }

    #[test]
    fn test_conflict_of_a_symlink() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = &dir.path().join("repo");
        fs::create_dir(repo_path)?;
        // what the link points at has conflict markers of its own, which aren't the link's
        let markers = "<<<<<<< a\nx\n=======\ny\n>>>>>>> b\n";
        fs::write(dir.path().join("ours.txt"), markers)?;
        let git = GitRepository::new(repo_path);
        git.init();
        let link = |target: &str| -> std::io::Result<()> {
            let _ = fs::remove_file(repo_path.join("link"));
            std::os::unix::fs::symlink(target, repo_path.join("link"))
        };
        link("../base.txt")?;
        git.add(&["link"]);
        git.commit("base", "2024-01-01");
        git.checkout_b("incoming");
        link("../theirs.txt")?;
        git.add(&["link"]);
        git.commit("incoming", "2024-01-02");
        git.checkout("master");
        link("../ours.txt")?;
        git.add(&["link"]);
        git.commit("existing", "2024-01-03");
        git_stdout(repo_path, &["merge", "incoming"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "link");
        let texts = |rows: &[crate::widget::conflict::ConflictRow]| {
            rows.iter().map(|row| row.text.clone()).collect::<Vec<_>>()
        };
        let view = state.conflict().unwrap().view.sides().unwrap();
        assert_eq!(texts(&view.ours), ["Symlink to ../ours.txt"]);
        assert_eq!(texts(&view.theirs), ["Symlink to ../theirs.txt"]);
        // no file to edit: the editor would open what it points at
        state.enter()?;
        state.move_conflict_item(Direction::Down);
        state.move_conflict_item(Direction::Down);
        assert_eq!(state.conflict().unwrap().item(), ConflictItem::MergeTool);
        Ok(())
    }

    // In the app, the sides of a conflicted file load on another thread, a big file taking a
    // while: the panel says which file meanwhile, and a key waits for them.
    #[test]
    fn test_conflict_loads_in_the_background() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["merge", "feature"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let ec = crate::event::EventController::without_terminal();
        let mut state = LocalChangesState::restore(&repository, test_ctx(), None, ec.sender());
        let pos = state
            .rows()
            .iter()
            .position(|r| *r.path == *"a.txt")
            .unwrap();
        state.move_cursor(pos);
        // as drawing does, before it polls what loads
        state.prepare_diff();
        assert!(matches!(state.beside, Beside::ConflictLoading(..)));
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        render_local_changes(&test_ctx(), true, area, &mut buf, &mut state);
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert!(
            rows.iter().any(|r| r.contains(" a.txt  conflicted ")),
            "{rows:#?}"
        );

        // as the next key does
        state.load_stale_diff();
        let conflict = state.conflict().unwrap().view.sides().unwrap();
        assert_eq!(conflict.theirs_label, "feature");
        Ok(())
    }

    // While what is beside the files loads, the keys on the files act at once, a drag picking
    // them too; those going into it wait for it, and space on a conflict, resolved through it.
    #[test]
    fn test_keys_on_the_files_dont_wait_for_the_diff() -> Result<(), Box<dyn std::error::Error>> {
        use UserEvent::*;
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let _git = diverged_branches(repo_path);
        git_stdout(repo_path, &["merge", "feature"]);
        fs::write(repo_path.join("new.txt"), "new\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let ec = crate::event::EventController::without_terminal();
        let mut state = LocalChangesState::restore(&repository, test_ctx(), None, ec.sender());
        let select = |state: &mut LocalChangesState, path: &str| {
            let pos = state.rows().iter().position(|r| *r.path == *path).unwrap();
            state.move_cursor(pos);
            // starts loading what is beside it, not polled yet
            state.load_diff();
        };
        select(&mut state, "new.txt");
        assert!(state.pane.loading_since().is_some());
        for event in [Select, ToggleSelect, Discard, Search, Unknown, NavigateDown] {
            assert!(!state.waits_for(event), "{event:?}");
        }
        assert!(state.waits_for(Confirm) && state.waits_for(FocusRight));
        select(&mut state, "a.txt");
        assert!(state.waits_for(Select));
        Ok(())
    }

    // In the app, space stages on another thread, the files reloading there after it, the screen
    // keeping up; an error shows once done, as a notice.
    #[test]
    fn test_stage_in_the_background() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = GitRepository::new(repo_path);
        git.init();
        git.commit("init", "2024-01-01");
        fs::write(repo_path.join("new.txt"), "new\n")?;
        fs::write(repo_path.join("gone.txt"), "gone\n")?;

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let ec = crate::event::EventController::without_terminal();
        let mut state = LocalChangesState::restore(&repository, test_ctx(), None, ec.sender());
        select_row(&mut state, "new.txt");
        state.select()?;
        assert!(state.files_loading.is_some());
        // as the next key does
        state.load_stale_diff();
        assert_eq!(paths(&state.changes.staged), ["new.txt"]);

        // gone before git adds it: the key acts, the error comes once done
        select_row(&mut state, "gone.txt");
        fs::remove_file(repo_path.join("gone.txt"))?;
        state.select()?;
        state.load_stale_diff();
        let notified = std::iter::from_fn(|| ec.try_recv())
            .any(|event| matches!(event, AppEvent::NotifyError(err) if err.contains("gone.txt")));
        assert!(notified);
        Ok(())
    }

    #[test]
    fn test_conflict_with_deleted_side() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_path = dir.path();
        let git = diverged_branches(repo_path);
        // master deletes the file that feature changes
        git_stdout(repo_path, &["rm", "--quiet", "a.txt"]);
        git.commit("delete", "2024-01-05");
        git_stdout(repo_path, &["merge", "feature"]);

        let repository = Repository::load(repo_path, SortCommit::Chronological, None)?;
        let mut state = LocalChangesState::load(&repository);
        select_row(&mut state, "a.txt");
        let conflict = state.conflict().unwrap().view.sides().unwrap();
        let texts = |rows: &[crate::widget::conflict::ConflictRow]| {
            rows.iter().map(|row| row.text.clone()).collect::<Vec<_>>()
        };
        assert_eq!(texts(&conflict.ours), ["(deleted)"]);
        assert_eq!(texts(&conflict.theirs), ["feature"]);

        // keeping the deleting side removes the file
        state.enter()?;
        state.select()?;
        state.load_stale_diff();
        assert!(!repo_path.join("a.txt").exists());
        assert!(state.changes.unstaged.is_empty());
        Ok(())
    }
}
