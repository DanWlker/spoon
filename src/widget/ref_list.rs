use std::{collections::HashSet, rc::Rc};

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::StatefulWidget,
};
use rustc_hash::{FxHashMap, FxHashSet};
use semver::Version;
use unicode_width::UnicodeWidthStr;

use crate::widget::tree_query::Toward;
use crate::{
    context::AppContext,
    git::{
        CommitHash, Head, LocalBranches, NamedRef, Ref, RefOrder, RemoteBranch, Stash, TrackState,
    },
    keybind::UserEvent,
    layout::{RowMap, Target},
    pointer::OnPicks,
    search::{SearchOptions, SearchOutcome},
    widget::{
        commit_list::{REMOTE_BRANCH_ICON, STASH_ICON, TAG_ICON},
        file_tree::{keep_guide_color, tree_guides, Guide},
        picks::Picks,
        style::{
            fold_marker, mark_picked_row, mark_selected_bar, mark_selected_row, panel_title,
            picked_note, render_panel, render_panel_scrollbar, spinner, tabs_shown, tabs_title,
            ListCursor,
        },
        tree_query::{find_around, highlighted_text, name_matches, SearchDirection, TreeQuery},
    },
};

// What a row of the tree is: a section, the detached HEAD or the branch without commits checked
// out (see `RefListState::set_head`), or a folder or ref by its full name, like "origin",
// "feature" or "origin/main".
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum NodeId {
    Section(RefSection),
    DetachedHead,
    Unborn,
    Name(String),
}

impl NodeId {
    fn name(&self) -> Option<&str> {
        match self {
            NodeId::Name(name) => Some(name),
            _ => None,
        }
    }
}

const BRANCH_ICON: &str = "\u{e725}";
const TREE_BRANCH_ROOT_TEXT: &str = "Branches";
const TREE_REMOTE_ROOT_TEXT: &str = "Remotes";
const TREE_TAG_ROOT_TEXT: &str = "Tags";
const TREE_STASH_ROOT_TEXT: &str = "Stashes";

// The sections of the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefSection {
    Branches,
    Remotes,
    Tags,
    Stashes,
}

impl RefSection {
    const ALL: [RefSection; 4] = [
        RefSection::Branches,
        RefSection::Remotes,
        RefSection::Tags,
        RefSection::Stashes,
    ];

    fn title(self) -> &'static str {
        match self {
            RefSection::Branches => TREE_BRANCH_ROOT_TEXT,
            RefSection::Remotes => TREE_REMOTE_ROOT_TEXT,
            RefSection::Tags => TREE_TAG_ROOT_TEXT,
            RefSection::Stashes => TREE_STASH_ROOT_TEXT,
        }
    }

    // In place of its title while another tab is shown, the sidebar being too narrow for all.
    fn icon(self) -> &'static str {
        match self {
            RefSection::Branches => BRANCH_ICON,
            RefSection::Remotes => REMOTE_BRANCH_ICON,
            RefSection::Tags => TAG_ICON,
            RefSection::Stashes => STASH_ICON,
        }
    }

    fn of_root(identifier: &NodeId) -> Option<RefSection> {
        match identifier {
            NodeId::Section(section) => Some(*section),
            _ => None,
        }
    }

    // The ref `name` of the section; None for a stash, which is no ref to work on.
    pub fn named(self, name: String) -> Option<NamedRef> {
        match self {
            RefSection::Branches => Some(NamedRef::Branch(name)),
            RefSection::Remotes => Some(NamedRef::RemoteBranch(name)),
            RefSection::Tags => Some(NamedRef::Tag(name)),
            RefSection::Stashes => None,
        }
    }

    // The section listing the ref.
    pub fn of(named: &NamedRef) -> RefSection {
        match named {
            NamedRef::Branch(_) => RefSection::Branches,
            NamedRef::RemoteBranch(_) => RefSection::Remotes,
            NamedRef::Tag(_) => RefSection::Tags,
        }
    }

    // The section listing `r`, a stash included.
    fn listing(r: &Ref) -> RefSection {
        match r {
            Ref::Branch { .. } => RefSection::Branches,
            Ref::RemoteBranch { .. } => RefSection::Remotes,
            Ref::Tag { .. } => RefSection::Tags,
            Ref::Stash { .. } => RefSection::Stashes,
        }
    }

    // What the refs of the section are, like "branches".
    pub fn plural(self) -> &'static str {
        match self {
            RefSection::Branches => "branches",
            RefSection::Remotes => "remote branches",
            RefSection::Tags => "tags",
            RefSection::Stashes => "stashes",
        }
    }
}

// The refs picked in the sidebar, all of one section so the commands on them make sense, in the
// order they were picked; None while nothing is picked. A visual selection just started has no
// name yet, see `section`.
#[derive(Debug, Default, Clone)]
pub struct RefPicks(Option<(RefSection, Picks<String>)>);

impl RefPicks {
    // The refs `names` of `section`, picked.
    pub fn new(section: RefSection, names: Vec<String>) -> Self {
        let mut picks = Picks::default();
        names.iter().for_each(|name| picks.insert(name));
        RefPicks((!picks.is_empty()).then_some((section, picks)))
    }

    // None while nothing is picked, a visual selection just started included.
    pub fn section(&self) -> Option<RefSection> {
        self.0
            .as_ref()
            .filter(|(_, picks)| !picks.is_empty())
            .map(|(section, _)| *section)
    }

    pub fn names(&self) -> &[String] {
        self.0.as_ref().map_or(&[], |(_, picks)| picks.as_slice())
    }

    pub fn is_empty(&self) -> bool {
        self.names().is_empty()
    }

    pub fn len(&self) -> usize {
        self.names().len()
    }

    fn contains(&self, section: RefSection, name: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|(s, picks)| *s == section && picks.contains(name))
    }

    // Keeps the names `keep` is true for.
    fn retain(&mut self, keep: impl Fn(RefSection, &str) -> bool) {
        if let Some((section, mut picks)) = self.0.take() {
            picks.retain(|name| keep(section, name));
            *self = RefPicks((!picks.is_empty()).then_some((section, picks)));
        }
    }

    // A visual selection starts in `section`, the one of the refs picked if any: what it picks
    // adds to them, see `Picks`.
    fn start_visual(&mut self, section: RefSection) {
        let (_, picks) = self.0.get_or_insert_with(|| (section, Picks::default()));
        picks.start_visual();
    }

    // The visual selection ended with `v`, see `Picks::finish_visual`.
    fn finish_visual(&mut self) {
        if let Some((_, picks)) = &mut self.0 {
            picks.finish_visual();
        }
        if self.is_empty() {
            self.0 = None;
        }
    }

    // Those picked before the visual selection, and `names`, the refs from its start to the
    // cursor, see `Picks::sync_visual`.
    fn sync_visual(&mut self, names: &[String]) {
        if let Some((_, picks)) = &mut self.0 {
            picks.sync_visual(names);
        }
    }
}

// What is selected in the sidebar, for its commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefSelection {
    // a section
    Section(RefSection),
    // a folder in a section, by its path: a remote ("origin"), or a prefix of names ("feature")
    Folder(RefSection, String),
    // a branch, remote branch or tag
    Ref(NamedRef),
    // a stash, by its name: "stash@{0}"
    Stash(String),
    // the detached HEAD, in the branches
    DetachedHead,
    // the branch checked out without commits yet, in the branches: no ref to work on
    Unborn,
}

#[derive(Debug)]
pub struct RefListState {
    roots: Vec<RefTreeNode>,
    visible_rows: Vec<VisibleRefRow>,
    // the indent markers of the visible rows, see `tree_guides`, made with them
    guides: Vec<Guide>,
    // its section is the tab shown; the section alone when the tab has no rows
    selected: Vec<NodeId>,
    // what was selected in the other tabs, to come back to
    left: FxHashMap<RefSection, Vec<NodeId>>,
    opened: HashSet<Vec<NodeId>>,
    // the row of `selected` and the rows shown, see `sync_cursor`
    cursor: ListCursor,
    picked: RefPicks,
    // what is shown beside the local branches, by name
    branches: LocalBranches,
    // the row of the checked-out branch, or of the detached HEAD, marked
    head: Option<NodeId>,
    // the commits of the stashes by name, their names change as stashes come and go
    stash_targets: FxHashMap<String, CommitHash>,
    query: TreeQuery,
}

// The commits of the stashes among `refs`, by name.
fn stash_targets(refs: &[&Ref]) -> FxHashMap<String, CommitHash> {
    refs.iter()
        .filter(|r| matches!(r, Ref::Stash { .. }))
        .map(|r| (r.name().to_string(), r.target().clone()))
        .collect()
}

impl RefListState {
    // `remotes` are the names of the remotes, the folders of their branches; `order` is the one of
    // the config.
    pub fn new(refs: &[&Ref], remotes: &[String], order: &RefOrder) -> Self {
        let selected = vec![NodeId::Section(RefSection::Branches)];
        let mut state = Self {
            roots: build_ref_tree_nodes(refs, remotes, order),
            visible_rows: Vec::new(),
            guides: Vec::new(),
            selected,
            left: FxHashMap::default(),
            opened: HashSet::new(),
            cursor: ListCursor::default(),
            picked: RefPicks::default(),
            branches: LocalBranches::default(),
            head: None,
            stash_targets: stash_targets(refs),
            query: TreeQuery::default(),
        };
        state.rebuild_visible_rows();
        state.sync_cursor();
        state
    }

    // The commits ahead of and behind the upstream of each local branch, and whether it is checked
    // out in another worktree, shown beside them.
    pub fn set_branches(&mut self, branches: LocalBranches) {
        self.branches = branches;
    }

    // Marks the checked-out branch and selects it first, its folders open.
    pub fn set_head(&mut self, head: &Head) {
        self.mark_head(head);
        let rows = self.all_rows();
        match rows.into_iter().find(|row| is_head(row, &self.head)) {
            Some(row) => self.reveal(row.identifier),
            None => self.rebuild_visible_rows(),
        }
    }

    // Marks the checked-out branch; a detached HEAD, or a branch git doesn't list as it has no
    // commits yet, gets a row of its own, first in the branches, like lazygit.
    fn mark_head(&mut self, head: &Head) {
        let (id, row) = match head {
            Head::Branch { name, .. } => (Some(NodeId::Name(name.clone())), None),
            Head::Detached { target } => (
                Some(NodeId::DetachedHead),
                Some(format!("HEAD (detached at {})", target.as_short_hash())),
            ),
            Head::Unborn { name } => (Some(NodeId::Unborn), Some(name.clone())),
            Head::None => (None, None),
        };
        if let (Some(id), Some(row)) = (&id, row) {
            let node = RefTreeNode::new(id.clone(), row, Vec::new());
            if let Some(branches) = self
                .roots
                .iter_mut()
                .find(|r| r.identifier == NodeId::Section(RefSection::Branches))
            {
                branches.children.insert(0, node);
            }
        }
        self.head = id;
    }

    pub fn picked(&self) -> &RefPicks {
        &self.picked
    }

    // Whether the refs are being picked from where the visual selection started.
    pub fn is_visual(&self) -> bool {
        self.cursor.is_visual()
    }

    // Starts or ends a visual selection on the selected ref or stash, picking the refs of its
    // section from where it started to the selected one. Only refs of one section can be picked.
    pub fn toggle_visual(&mut self) -> Result<(), String> {
        if self.cursor.is_visual() {
            self.cursor.cancel_visual();
            self.picked.finish_visual();
            return Ok(());
        }
        let Some(row) = self.visible_rows.get(self.cursor.selected()) else {
            return Ok(());
        };
        let section = RefSection::of_root(&row.identifier[0]);
        let Some(section) =
            section.filter(|_| row.kind == RowKind::Ref && row.identifier.len() > 1)
        else {
            return Ok(());
        };
        if let Some(picked) = self.picked.section().filter(|picked| *picked != section) {
            let plural = picked.plural();
            return Err(format!(
                "Only {plural} can be picked with the picked {plural}, esc clears them"
            ));
        }
        self.cursor.toggle_visual();
        self.picked.start_visual(section);
        self.sync_visual_picks();
        Ok(())
    }

    // The section of the visual selection running, the one its picks are of, see `toggle_visual`;
    // asked of the cursor, so a selection a collapse ended has none.
    fn visual_section(&self) -> Option<RefSection> {
        let picked = self.picked.0.as_ref().filter(|_| self.cursor.is_visual());
        picked.map(|(section, _)| *section)
    }

    fn sync_visual_picks(&mut self) {
        let Some(range) = self.cursor.visual_range(self.visible_rows.len()) else {
            return;
        };
        let Some(section) = self.visual_section() else {
            return;
        };
        // the refs of its section only, see `toggle_visual`
        let names: Vec<String> = self.visible_rows[range]
            .iter()
            .filter(|row| {
                row.kind == RowKind::Ref && RefSection::of_root(&row.identifier[0]) == Some(section)
            })
            .filter_map(|row| row.identifier.last().and_then(NodeId::name))
            .map(String::from)
            .collect();
        self.picked.sync_visual(&names);
    }

    pub fn clear_picks(&mut self) {
        self.cursor.cancel_visual();
        self.picked = RefPicks::default();
    }

    // Selects the row at `row` of those shown, as the mouse does, see `OnPicks`.
    pub fn point(&mut self, row: Option<usize>, picks: OnPicks) {
        // no row, on empty space, is none picked
        let shown = row.and_then(|row| self.visible_rows.get(row));
        if picks == OnPicks::ClearUnlessPicked && !shown.is_some_and(|shown| self.is_picked(shown))
        {
            self.clear_picks();
        }
        let Some(row) = row.filter(|row| *row < self.visible_rows.len()) else {
            return;
        };
        self.select_visible_index(row);
        self.sync_visual_picks();
    }

    // Whether the row is a picked ref or stash.
    fn is_picked(&self, row: &VisibleRefRow) -> bool {
        row.kind == RowKind::Ref
            && row.identifier.len() > 1
            && RefSection::of_root(&row.identifier[0]).is_some_and(|section| {
                row.identifier
                    .last()
                    .and_then(NodeId::name)
                    .is_some_and(|name| self.picked.contains(section, name))
            })
    }

    // Fits the rows in `area`, the sidebar inside its borders, as laid out before the keys are
    // handled, for ctrl-d and ctrl-u to know the rows shown before it is drawn.
    pub fn fit(&mut self, area: Rect, scrolloff: usize) {
        let height = area.height.saturating_sub(2) as usize;
        self.cursor.fit(height, self.visible_rows.len(), scrolloff);
    }

    // Moves by every key scrolling the sidebar: the movement keys, ctrl-d and ctrl-u, and the
    // page and line keys; returns whether `event` was one of them.
    pub fn handle_move(&mut self, event: UserEvent) -> bool {
        let total = self.visible_rows.len();
        let mut cursor = self.cursor;
        if !cursor.navigate(event, total) {
            return false;
        }
        let moved = cursor.selected() != self.cursor.selected();
        self.cursor = cursor;
        // the wheel scrolls the rows alone, as in every list: selecting the row again would scroll
        // back to it
        if moved {
            self.select_visible_index(self.cursor.selected());
        }
        self.sync_visual_picks();
        true
    }

    pub fn open_node(&mut self) {
        if self
            .visible_rows
            .iter()
            .any(|row| row.identifier == self.selected && row.kind == RowKind::Folder)
            && self.opened.insert(self.selected.clone())
        {
            self.rebuild_visible_rows();
            self.sync_cursor();
        }
    }

    // Opens or closes the selected node; returns false when it has no children.
    pub fn toggle_node(&mut self) -> bool {
        let has_children = self
            .visible_rows
            .iter()
            .any(|row| row.identifier == self.selected && row.kind == RowKind::Folder);
        if !has_children {
            return false;
        }
        if !self.opened.remove(&self.selected) {
            self.opened.insert(self.selected.clone());
        }
        self.rebuild_visible_rows();
        self.sync_cursor();
        self.sync_visual_picks();
        true
    }

    pub fn close_node(&mut self) {
        if self.opened.remove(&self.selected) {
            self.rebuild_visible_rows();
        } else if self.selected.len() > 2 {
            self.selected.pop();
        }
        self.sync_cursor();
        self.sync_visual_picks();
    }

    // The ref selected as git names it, to find its commit in the graph: "refs/heads/main",
    // "stash@{0}", or "HEAD" for the detached HEAD.
    pub fn selected_git_name(&self) -> Option<String> {
        match self.selection() {
            RefSelection::Ref(named) => Some(named.full_name()),
            RefSelection::Stash(name) => Some(name),
            RefSelection::DetachedHead => Some("HEAD".into()),
            RefSelection::Section(_) | RefSelection::Folder(..) | RefSelection::Unborn => None,
        }
    }

    // Shows the tab after (or before) the one shown, round.
    pub fn select_section(&mut self, toward: Toward) {
        let sections = RefSection::ALL;
        let current = sections.iter().position(|s| *s == self.section());
        self.open_section(sections[toward.around(current, sections.len())]);
    }

    // The tab shown.
    fn section(&self) -> RefSection {
        // the selection is never empty, see `sync_cursor`
        RefSection::of_root(&self.selected[0]).unwrap_or(RefSection::Branches)
    }

    pub fn open_section(&mut self, section: RefSection) {
        if section == self.section() {
            return;
        }
        let selected = self.left.remove(&section);
        let selected = selected.unwrap_or_else(|| vec![NodeId::Section(section)]);
        self.left.insert(
            self.section(),
            std::mem::replace(&mut self.selected, selected),
        );
        self.rebuild_visible_rows();
        self.cursor.select(0, self.visible_rows.len());
        self.sync_cursor();
        self.sync_visual_picks();
    }

    pub fn selection(&self) -> RefSelection {
        let section = self.section();
        let is_ref = self.selected.len() > 1
            && self
                .visible_rows
                .iter()
                .any(|row| row.identifier == self.selected && row.kind == RowKind::Ref);
        match self.selected.last() {
            Some(NodeId::DetachedHead) => RefSelection::DetachedHead,
            Some(NodeId::Unborn) => RefSelection::Unborn,
            Some(NodeId::Name(name)) if is_ref => match section.named(name.clone()) {
                Some(named) => RefSelection::Ref(named),
                None => RefSelection::Stash(name.clone()),
            },
            Some(NodeId::Name(path)) => RefSelection::Folder(section, path.clone()),
            _ => RefSelection::Section(section),
        }
    }

    // Shows the refs of the reloaded repository, keeping the selection, the opened nodes and the
    // picked refs still there.
    pub fn set_refs(&mut self, refs: &[&Ref], remotes: &[String], order: &RefOrder, head: &Head) {
        // a stash by its commit, as stash@{0} names another once one is stashed
        let stash_targets = stash_targets(refs);
        if self.stash_targets != stash_targets {
            let names: FxHashMap<&CommitHash, &String> = stash_targets
                .iter()
                .map(|(name, target)| (target, name))
                .collect();
            let renamed = |name: &str| {
                let target = self.stash_targets.get(name)?;
                names.get(target).map(|name| name.to_string())
            };
            if self.picked.section() == Some(RefSection::Stashes) {
                let picked = self.picked.names().iter();
                let picked = picked.filter_map(|name| renamed(name)).collect();
                self.picked = RefPicks::new(RefSection::Stashes, picked);
            }
            // the ends of a visual selection too: one stashed meanwhile would be picked with them
            if self.is_visual() && self.section() == RefSection::Stashes {
                let rows = self.visible_rows.iter_mut().map(|row| &mut row.identifier);
                for identifier in rows.chain([&mut self.selected]) {
                    if let [_, NodeId::Name(name)] = &mut identifier[..] {
                        // one gone keeps a name that is no stash's, as it would be another's
                        *name = renamed(name).unwrap_or_default();
                    }
                }
            }
        }
        self.stash_targets = stash_targets;
        // in a set: looked up for each of thousands of tags picked, it took a quarter of a second
        let listed: FxHashSet<(RefSection, &str)> = refs
            .iter()
            .map(|r| (RefSection::listing(r), r.name()))
            .collect();
        self.picked
            .retain(|section, name| listed.contains(&(section, name)));
        self.roots = build_ref_tree_nodes(refs, remotes, order);
        self.mark_head(head);
        // the rows shown stay, around the selection kept
        self.rebuild_visible_rows();
        self.sync_cursor();
        self.sync_visual_picks();
    }

    pub fn query(&self) -> &TreeQuery {
        &self.query
    }

    pub fn query_mut(&mut self) -> &mut TreeQuery {
        &mut self.query
    }

    // Starts typing a search, which goes from the selected row.
    pub fn start_search(&mut self) {
        let from = self.selected_in(&self.all_rows());
        self.query.start_search(from);
    }

    // Selects the row matching the search in `direction`, in closed folders too, opening them.
    pub fn search(&mut self, direction: SearchDirection, options: SearchOptions) {
        let Some(query) = self.query.search() else {
            return;
        };
        let rows = self.all_rows();
        let from = self.query.step_from(self.selected_in(&rows));
        let found = find_around(rows.len(), from, direction, |i| {
            row_matches(&rows[i], query, options)
        });
        let Some(found) = found else {
            return;
        };
        self.reveal(rows[found].identifier.clone());
        self.sync_visual_picks();
    }

    // Selects the row of `identifier`, opening the folders it is in.
    fn reveal(&mut self, identifier: Vec<NodeId>) {
        for n in 1..identifier.len() {
            self.opened.insert(identifier[..n].to_vec());
        }
        self.selected = identifier;
        self.rebuild_visible_rows();
        self.sync_cursor();
    }

    // How the search went, over every row, in closed folders too; None without one.
    pub fn search_outcome(&self, options: SearchOptions) -> Option<SearchOutcome> {
        let query = self.query.search()?;
        let rows = self.all_rows();
        let matched = rows.iter().map(|row| row_matches(row, query, options));
        Some(SearchOutcome::of(query, self.selected_in(&rows), matched))
    }

    // Every row, as if every node were open.
    fn all_rows(&self) -> Vec<VisibleRefRow> {
        let mut rows = Vec::new();
        collect_visible_rows(&self.roots, None, &[], &mut rows);
        rows
    }

    // The selected row among `rows`, those of `all_rows`, built once a search.
    fn selected_in(&self, rows: &[VisibleRefRow]) -> usize {
        rows.iter()
            .position(|row| row.identifier == self.selected)
            .unwrap_or(0)
    }

    fn selected_index(&self) -> Option<usize> {
        self.visible_rows
            .iter()
            .position(|row| row.identifier == self.selected)
    }

    fn select_visible_index(&mut self, index: usize) {
        if let Some(row) = self.visible_rows.get(index) {
            self.selected.clone_from(&row.identifier);
            self.sync_cursor();
        }
    }

    // Keeps the cursor on the row of `selected`, scrolling to it, once it moved or the rows
    // changed: gone, on the folder it was in, else on the row now in its place.
    fn sync_cursor(&mut self) {
        while self.selected.len() > 1 && self.selected_index().is_none() {
            self.selected.pop();
        }
        if self.selected.len() == 1 {
            let at = self
                .cursor
                .selected()
                .min(self.visible_rows.len().saturating_sub(1));
            if let Some(row) = self.visible_rows.get(at) {
                self.selected.clone_from(&row.identifier);
            }
        }
        if let Some(index) = self.selected_index() {
            self.cursor.select(index, self.visible_rows.len());
        }
    }

    // A visual selection goes on from its start wherever its row is now, keeping what it picked,
    // and ends when the start is no longer shown, like in a collapsed folder.
    fn rebuild_visible_rows(&mut self) {
        let start = self.cursor.visual_start();
        let before = start.map(|_| std::mem::take(&mut self.visible_rows));
        self.visible_rows.clear();
        let tab = &self.selected[..1];
        let root = self.roots.iter().find(|root| root.identifier == tab[0]);
        if let Some(root) = root {
            let opened = Some(&self.opened);
            collect_visible_rows(&root.children, opened, tab, &mut self.visible_rows);
        }
        self.rebuild_guides();
        let Some(before) = before else {
            return;
        };
        let start = start.and_then(|i| before.get(i)).and_then(|start| {
            let rows = &self.visible_rows;
            rows.iter().position(|r| r.identifier == start.identifier)
        });
        self.cursor.set_visual_start(start);
        let rows = &self.visible_rows;
        let changed = before.len() != rows.len()
            || before
                .iter()
                .zip(rows)
                .any(|(a, b)| a.identifier != b.identifier);
        if let Some((_, picks)) = &mut self.picked.0 {
            match start {
                None => picks.end_visual(),
                Some(_) if changed => picks.keep_visual(),
                Some(_) => {}
            }
        }
    }

    // The lines of the tree, like the file trees'; a folder's fold marker and the checked-out
    // branch's dot go in their own column.
    fn rebuild_guides(&mut self) {
        let head = &self.head;
        self.guides = tree_guides(
            self.visible_rows
                .iter()
                // the refs of the tab, right under its section, are its top level
                .map(|row| {
                    (
                        row.depth - 1,
                        row.kind == RowKind::Folder || is_head(row, head),
                    )
                }),
        );
    }
}

// Whether `row` is the checked-out branch `head`, or the detached HEAD.
fn is_head(row: &VisibleRefRow, head: &Option<NodeId>) -> bool {
    row.depth > 0
        && row.identifier[0] == NodeId::Section(RefSection::Branches)
        && head.as_ref() == row.identifier.last()
}

// Whether a search matches the row by the text it shows: a branch, remote branch, tag, folder,
// remote or stash (by its message), not a section or the detached HEAD.
fn row_matches(row: &VisibleRefRow, query: &str, options: SearchOptions) -> bool {
    row.identifier.last().and_then(NodeId::name).is_some()
        && name_matches(&row.name, query, options)
}

#[derive(Debug)]
struct VisibleRefRow {
    identifier: Vec<NodeId>,
    name: String,
    depth: usize,
    kind: RowKind,
}

// What a row of the sidebar is: a ref, or a section, a folder or a remote, which may be empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Ref,
    Folder,
    EmptyFolder,
}

// The rows of `nodes` shown with the `opened` nodes; with None, all of them.
fn collect_visible_rows(
    nodes: &[RefTreeNode],
    opened: Option<&HashSet<Vec<NodeId>>>,
    parent: &[NodeId],
    rows: &mut Vec<VisibleRefRow>,
) {
    for node in nodes {
        let mut identifier = parent.to_vec();
        identifier.push(node.identifier.clone());
        rows.push(VisibleRefRow {
            identifier: identifier.clone(),
            name: node.name.clone(),
            depth: parent.len(),
            kind: match (node.folder, node.children.is_empty()) {
                (_, false) => RowKind::Folder,
                (true, true) => RowKind::EmptyFolder,
                (false, true) => RowKind::Ref,
            },
        });
        if opened.is_none_or(|opened| opened.contains(&identifier)) {
            collect_visible_rows(&node.children, opened, &identifier, rows);
        }
    }
}

// The sidebar beside the page: shown, focused, or shrunk to its title by pressing its number again
// while focused, which the focus leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarMode {
    Shown,
    Focused,
    Collapsed,
}

pub struct RefList {
    ctx: Rc<AppContext>,
    mode: SidebarMode,
}

impl RefList {
    pub fn new(ctx: Rc<AppContext>, mode: SidebarMode) -> RefList {
        RefList { ctx, mode }
    }
}

impl StatefulWidget for RefList {
    type State = RefListState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        let theme = &self.ctx.color_theme;
        let focused = self.mode == SidebarMode::Focused;
        // only the title is shown
        let collapsed = self.mode == SidebarMode::Collapsed;
        let current = state.section();
        let picked = picked_note(state.picked.len()).map(|note| match state.picked.section() {
            // those of another tab, which the commands work on too
            Some(section) if section != current => {
                format!("{} in {}", state.picked.len(), section.title())
            }
            _ => note,
        });
        let (title, tabs) = match picked {
            // only the count while collapsed, the title being as narrow
            _ if collapsed => {
                let picked = (!state.picked.is_empty()).then(|| state.picked.len().to_string());
                (panel_title("[1]", picked, focused, theme), vec![])
            }
            // no room for the other tabs beside it
            Some(picked) => {
                let title = panel_title(current.title(), Some(picked), focused, theme);
                (title, vec![])
            }
            // the others by their icons, the sidebar being too narrow for their names
            None => {
                let tabs = RefSection::ALL.map(|section| match section == current {
                    true => (section, section.title()),
                    false => (section, section.icon()),
                });
                tabs_title(1, tabs, current, focused, theme, area)
            }
        };
        let inner = render_panel(buf, area, title, focused, theme);
        let mut layout = self.ctx.layout.borrow_mut();
        layout.frame(Target::Sidebar, area);
        for (section, area) in tabs {
            layout.record(Target::RefsTab(section), area, RowMap::None);
        }
        drop(layout);
        if collapsed || inner.width == 0 || inner.height == 0 {
            return;
        }

        let height = inner.height as usize;
        let total = state.visible_rows.len();
        let scrolloff = self.ctx.ui_config.common.scrolloff as usize;
        let offset = state.cursor.fit(height, total, scrolloff);
        let thumb = render_panel_scrollbar(buf, area, total, offset, focused, theme);
        self.ctx
            .layout
            .borrow_mut()
            .record_thumb(Target::Sidebar, thumb);
        let rows = RowMap::Rows {
            first: offset,
            count: total,
        };
        self.ctx
            .layout
            .borrow_mut()
            .record(Target::Sidebar, inner, rows);

        let item_style = Style::default().fg(theme.fg);

        let branches = NodeId::Section(RefSection::Branches);
        let options = self.ctx.search_options.get();
        // what runs on a branch, like lazygit's "Pushing |", in place of its counts
        let running = self.ctx.running_tasks.borrow();
        let statuses: Vec<_> = running
            .iter()
            .filter_map(|running| running.task.branch_status.as_ref())
            .collect();
        for ((line, row), guide) in state
            .visible_rows
            .iter()
            .skip(offset)
            .take(height)
            .enumerate()
            .zip(state.guides.iter().skip(offset))
        {
            let y = inner.y + line as u16;
            let guide = guide.text();
            // the checked-out branch, like `git branch`
            let head = is_head(row, &state.head);
            let symbol = if head {
                "● "
            } else if row.kind != RowKind::Folder {
                ""
            } else {
                fold_marker(state.opened.contains(&row.identifier))
            };
            let (guide_x, _) = buf.set_stringn(
                inner.x,
                y,
                &guide,
                inner.width as usize,
                Style::default().fg(theme.divider_fg),
            );
            let symbol_style = if head {
                Style::default().fg(theme.list_ref_head_fg)
            } else {
                Style::default().fg(theme.muted_fg)
            };
            let room = inner.right().saturating_sub(guide_x) as usize;
            let (text_x, _) = buf.set_stringn(guide_x, y, symbol, room, symbol_style);
            let remaining = inner.width.saturating_sub(text_x - inner.x);
            let picked = state.is_picked(row);
            let style = if head {
                item_style
                    .fg(theme.list_ref_head_fg)
                    .add_modifier(Modifier::BOLD)
            } else if row.kind != RowKind::Ref {
                item_style.fg(theme.file_tree_dir_fg)
            } else {
                item_style
            };
            // a local branch: the commits to push and to pull, after its name
            let branch = (row.identifier[0] == branches)
                .then(|| row.identifier.last().and_then(NodeId::name))
                .flatten();
            let running = statuses
                .iter()
                .find(|status| branch == Some(status.branch.as_str()));
            let tracking = branch
                .filter(|_| running.is_none())
                .and_then(|branch| state.branches.tracking.get(branch));
            // a stash's message can hold tabs
            let name = tabs_shown(&row.name);
            let mut counts = vec![];
            match tracking.map(|t| t.state) {
                Some(TrackState::Counts { ahead, behind }) => {
                    if ahead > 0 {
                        counts.push((format!("↑{ahead}"), theme.status_success_fg));
                    }
                    if behind > 0 {
                        counts.push((format!("↓{behind}"), theme.status_warn_fg));
                    }
                }
                // like lazygit's "upstream gone"
                Some(TrackState::Gone) => counts.push(("gone".into(), theme.status_error_fg)),
                None => {}
            }
            if branch.is_some_and(|branch| state.branches.elsewhere.contains(branch)) {
                counts.push(("worktree".into(), theme.muted_fg));
            }
            if let Some(status) = running {
                // shortened to "↑ ∙●∙" when the name leaves no room for "Pushing ∙●∙"
                let room = (remaining as usize).saturating_sub(name.width() + 1);
                let label = format!("{} {}", status.label, spinner());
                let label = if label.width() <= room {
                    label
                } else {
                    format!("{} {}", status.short, spinner())
                };
                counts.push((label, theme.highlight_fg));
            }
            let counts_width: usize = counts.iter().map(|(c, _)| c.width() + 1).sum();
            let name_width = (remaining as usize).saturating_sub(counts_width);
            let search = state
                .query
                .search()
                .filter(|_| row.identifier.last().and_then(NodeId::name).is_some());
            let text = highlighted_text(&row.name, row.name.len(), style, search, options, theme);
            let (mut x, _) = buf.set_line(text_x, y, &Line::from(text), name_width as u16);
            for (count, fg) in counts {
                let width = inner.right().saturating_sub(x + 1) as usize;
                (x, _) = buf.set_stringn(x + 1, y, count, width, Style::default().fg(fg));
            }
            if picked {
                mark_picked_row(buf, Rect::new(inner.x, y, inner.width, 1), theme);
            }
            if row.identifier == state.selected {
                // while selecting, the cursor is picked like the refs it extends; after v stops
                // it goes back to the selected color
                if state.is_visual() {
                    mark_picked_row(buf, Rect::new(inner.x, y, inner.width, 1), theme);
                    if inner.x > 0 {
                        mark_selected_bar(buf, inner.x - 1, y, focused, theme);
                    }
                } else {
                    mark_selected_row(buf, inner, y, focused, theme);
                }
            }
            keep_guide_color(buf, inner, y, &guide, theme);
        }
    }
}

fn build_ref_tree_nodes(refs: &[&Ref], remotes: &[String], order: &RefOrder) -> Vec<RefTreeNode> {
    let mut branch_refs = Vec::new();
    let mut remote_refs = Vec::new();
    let mut tag_refs = Vec::new();
    let mut stash_refs = Vec::new();

    for &r in refs {
        match r {
            Ref::Tag { name, .. } => tag_refs.push(name.into()),
            Ref::Branch { name, .. } => branch_refs.push(name.into()),
            Ref::RemoteBranch { name, .. } => remote_refs.push(name.into()),
            Ref::Stash {
                name,
                message,
                target,
            } => stash_refs.push(Stash {
                name: name.clone(),
                message: message.clone(),
                target: target.clone(),
            }),
        }
    }

    let branches = order.branches.as_ref();
    let branch_nodes =
        ordered_ref_tree_nodes(branch_refs, "refs/heads/", branches, sort_branch_tree_nodes);
    let remote_nodes = remotes_to_ref_tree_nodes(remote_refs, remotes, branches);
    let tags = order.tags.as_ref();
    let tag_nodes = ordered_ref_tree_nodes(tag_refs, "refs/tags/", tags, sort_tag_tree_nodes);
    sort_stashes(&mut stash_refs);
    let stash_nodes = refs_to_stash_ref_tree_nodes(stash_refs);

    let section = |section, text: &str, children| {
        RefTreeNode::new(NodeId::Section(section), text.into(), children)
    };
    vec![
        section(RefSection::Branches, TREE_BRANCH_ROOT_TEXT, branch_nodes),
        section(RefSection::Remotes, TREE_REMOTE_ROOT_TEXT, remote_nodes),
        section(RefSection::Tags, TREE_TAG_ROOT_TEXT, tag_nodes),
        section(RefSection::Stashes, TREE_STASH_ROOT_TEXT, stash_nodes),
    ]
}

#[derive(Debug)]
struct RefTreeNode {
    identifier: NodeId,
    name: String,
    children: Vec<RefTreeNode>,
    // a remote, a folder even without branches; others are folders when they have children
    folder: bool,
}

impl RefTreeNode {
    fn new(identifier: NodeId, name: String, children: Vec<Self>) -> Self {
        Self {
            identifier,
            name,
            children,
            folder: false,
        }
    }
}

fn refs_to_stash_ref_tree_nodes(stashes: Vec<Stash>) -> Vec<RefTreeNode> {
    let mut nodes: Vec<RefTreeNode> = Vec::new();
    for Stash { name, message, .. } in stashes {
        let node = RefTreeNode {
            identifier: NodeId::Name(name),
            name: message.to_string(),
            children: Vec::new(),
            folder: false,
        };
        nodes.push(node);
    }
    nodes
}

// A folder for each remote, named in full even with a '/' in its name, with its branches in
// folders by the '/' in their names; then the branches of no remote known, like those of a
// removed one, in folders by every '/'.
fn remotes_to_ref_tree_nodes(
    ref_names: Vec<String>,
    remotes: &[String],
    order: Option<&FxHashMap<String, usize>>,
) -> Vec<RefTreeNode> {
    let mut by_remote: Vec<(String, Vec<String>)> =
        remotes.iter().map(|r| (r.clone(), vec![])).collect();
    let mut unknown = vec![];
    for name in ref_names {
        match RemoteBranch::parse(remotes, &name) {
            Some(RemoteBranch { remote, branch }) => {
                let i = remotes.iter().position(|r| *r == remote).unwrap();
                by_remote[i].1.push(branch);
            }
            None => unknown.push(name),
        }
    }
    // every remote, so one not fetched yet can still be edited or removed
    let mut nodes: Vec<RefTreeNode> = by_remote
        .into_iter()
        .map(|(remote, branches)| {
            let prefix = format!("refs/remotes/{remote}/");
            let mut children =
                ordered_ref_tree_nodes(branches, &prefix, order, sort_branch_tree_nodes);
            prefix_identifiers(&mut children, &remote);
            RefTreeNode {
                folder: true,
                ..RefTreeNode::new(NodeId::Name(remote.clone()), remote, children)
            }
        })
        .collect();
    let unknown = ordered_ref_tree_nodes(unknown, "refs/remotes/", order, sort_branch_tree_nodes);
    nodes.extend(unknown);
    nodes
}

// The identifiers of the nodes under the folder `prefix`, which are their full names.
fn prefix_identifiers(nodes: &mut [RefTreeNode], prefix: &str) {
    for node in nodes {
        if let NodeId::Name(name) = &mut node.identifier {
            *name = format!("{prefix}/{name}");
        }
        prefix_identifiers(&mut node.children, prefix);
    }
}

// In the `order` of the config, a folder where its first ref goes, else by `sort`; `prefix` makes
// the full names of the refs.
fn ordered_ref_tree_nodes(
    mut ref_names: Vec<String>,
    prefix: &str,
    order: Option<&FxHashMap<String, usize>>,
    sort: fn(&mut [RefTreeNode]),
) -> Vec<RefTreeNode> {
    let Some(order) = order else {
        let mut nodes = refs_to_ref_tree_nodes(ref_names);
        sort(&mut nodes);
        return nodes;
    };
    // one made since they were listed goes last
    ref_names.sort_by_cached_key(|name| {
        let place = order.get(&format!("{prefix}{name}"));
        (place.copied().unwrap_or(usize::MAX), name.clone())
    });
    refs_to_ref_tree_nodes(ref_names)
}

fn refs_to_ref_tree_nodes(ref_names: Vec<String>) -> Vec<RefTreeNode> {
    let mut nodes: Vec<RefTreeNode> = Vec::new();
    // where each node is among its parent's children, by its full name, which only it has
    let mut index_of: FxHashMap<String, usize> = FxHashMap::default();

    for ref_name in ref_names {
        let mut current_nodes = &mut nodes;
        let mut parent_identifier = String::new();

        for part in ref_name.split('/') {
            // the full name up to this part
            let identifier = if parent_identifier.is_empty() {
                part.to_string()
            } else {
                format!("{parent_identifier}/{part}")
            };
            if let Some(&index) = index_of.get(&identifier) {
                current_nodes = &mut current_nodes[index].children;
                parent_identifier = identifier;
            } else {
                index_of.insert(identifier.clone(), current_nodes.len());
                let node = RefTreeNode {
                    identifier: NodeId::Name(identifier.clone()),
                    name: part.to_string(),
                    children: Vec::new(),
                    folder: false,
                };
                current_nodes.push(node);
                current_nodes = current_nodes.last_mut().unwrap().children.as_mut();
                parent_identifier = identifier;
            }
        }
    }

    nodes
}

fn sort_branch_tree_nodes(nodes: &mut [RefTreeNode]) {
    nodes.sort_by(|a, b| {
        b.children
            .len()
            .cmp(&a.children.len())
            .then(a.name.cmp(&b.name))
    });
    for node in nodes {
        sort_branch_tree_nodes(&mut node.children);
    }
}

// The versions newest first, then the other names in order; in every folder, each name parsed once.
fn sort_tag_tree_nodes(nodes: &mut [RefTreeNode]) {
    nodes.sort_by_cached_key(|node| {
        let version = parse_semantic_version_tag(&node.name);
        (std::cmp::Reverse(version), node.name.clone())
    });
    for node in nodes {
        sort_tag_tree_nodes(&mut node.children);
    }
}

// Stashes by their index, stash@{2} before stash@{10}, those without one last.
fn sort_stashes(stashes: &mut [Stash]) {
    stashes.sort_by_key(|stash| stash.index().unwrap_or(usize::MAX));
}

fn parse_semantic_version_tag(tag: &str) -> Option<Version> {
    let tag = tag.trim_start_matches('v');
    Version::parse(tag).ok()
}

#[cfg(test)]
mod tests {
    use ratatui::{buffer::Buffer, layout::Rect, widgets::StatefulWidget};

    use super::*;
    use crate::{
        color::ColorTheme,
        test_support::ui::{
            assert_guides_keep_color, assert_row_bg, assert_selected_keeps_text, column_of,
            find_row, panel_row, test_ctx,
        },
    };

    // Renders the sidebar, `focused` or not, into a buffer.
    fn draw(state: &mut RefListState, focused: bool) -> Buffer {
        let area = Rect::new(0, 0, 30, 12);
        let mut buf = Buffer::empty(area);
        let mode = if focused {
            SidebarMode::Focused
        } else {
            SidebarMode::Shown
        };
        RefList::new(test_ctx(), mode).render(area, &mut buf, state);
        buf
    }

    // Moves the selection to the row named `name`, from the top.
    fn select(state: &mut RefListState, name: &str) {
        state.handle_move(UserEvent::GoToTop);
        for _ in 0..50 {
            if state.selected.last().and_then(NodeId::name) == Some(name) {
                return;
            }
            state.handle_move(UserEvent::NavigateDown);
        }
        panic!("no row {name}");
    }

    impl RefListState {
        fn reset_tree_status(&mut self, selected: Vec<NodeId>, opened: Vec<Vec<NodeId>>) {
            self.opened = opened.into_iter().collect();
            self.selected = selected;
            self.rebuild_visible_rows();
            self.sync_cursor();
        }
    }

    #[test]
    fn test_rows_look_like_the_other_lists() {
        let branch = |name: &str| Ref::Branch {
            name: name.into(),
            target: "a".repeat(40).as_str().into(),
        };
        let (one, two, main) = (branch("feature/one"), branch("feature/two"), branch("main"));
        let mut state = RefListState::new(&[&one, &two, &main], &[], &RefOrder::default());
        select(&mut state, "feature");
        state.open_node();
        let theme = ColorTheme::default();

        for focused in [true, false] {
            select(&mut state, "feature/two");
            let plain = draw(&mut state, focused);
            select(&mut state, "feature/one");
            let selected = draw(&mut state, focused);
            let y = find_row(&selected, "one");
            let row = panel_row(&selected, "Branches", y, 1);
            // the background across the row, focused or not; the text as it was
            assert_row_bg(&selected, row, theme.list_selected_bg);
            assert_selected_keeps_text(&plain, &selected, row);
            assert_guides_keep_color(&selected, row, &theme);
        }

        // a picked branch: across the row too
        state.toggle_visual().unwrap();
        state.toggle_visual().unwrap();
        select(&mut state, "main");
        let buf = draw(&mut state, true);
        let y = find_row(&buf, "one");
        let row = panel_row(&buf, "Branches", y, 1);
        assert_row_bg(&buf, row, theme.list_picked_bg);
        assert_guides_keep_color(&buf, row, &theme);
    }

    #[test]
    fn test_visual_selection_of_refs_follows_the_cursor_back() {
        let branch = |name: &str| Ref::Branch {
            name: name.into(),
            target: "a".repeat(40).as_str().into(),
        };
        let branches: Vec<Ref> = ["a", "b", "c", "d", "e"].map(branch).into();
        let refs: Vec<&Ref> = branches.iter().collect();
        let mut state = RefListState::new(&refs, &[], &RefOrder::default());
        // e picked on its own first, kept by the selection after it
        select(&mut state, "e");
        state.toggle_visual().unwrap();
        state.toggle_visual().unwrap();
        // moving back unpicks what the selection went over, like the commit list
        select(&mut state, "a");
        state.toggle_visual().unwrap();
        (0..3).for_each(|_| _ = state.handle_move(UserEvent::NavigateDown));
        assert_eq!(state.picked().names(), ["e", "a", "b", "c", "d"]);
        (0..2).for_each(|_| _ = state.handle_move(UserEvent::NavigateUp));
        assert_eq!(state.picked().names(), ["e", "a", "b"]);
        state.toggle_visual().unwrap();
        assert_eq!(state.picked().names(), ["e", "a", "b"]);
    }

    #[test]
    fn test_picks_of_one_section() {
        let branch = |name: &str| Ref::Branch {
            name: name.into(),
            target: "a".repeat(40).as_str().into(),
        };
        let tag = Ref::Tag {
            name: "v1".into(),
            target: "a".repeat(40).as_str().into(),
        };
        let (a, b) = (branch("a"), branch("b"));
        let refs = [&a, &b, &tag];
        let mut state = RefListState::new(&refs, &[], &RefOrder::default());
        state.toggle_visual().unwrap();
        state.handle_move(UserEvent::NavigateDown);
        state.toggle_visual().unwrap();
        assert_eq!(state.picked().names(), ["a", "b"]);
        // v v on a picked ref unpicks it, keeping the others
        select(&mut state, "a");
        state.toggle_visual().unwrap();
        state.toggle_visual().unwrap();
        assert_eq!(state.picked().names(), ["b"]);

        // it stops in another tab, keeping the refs picked in this one
        state.toggle_visual().unwrap();
        state.select_section(Toward::Next);
        assert!(!state.is_visual());
        assert_eq!(state.picked().names(), ["b", "a"]);
        // a tag can't be picked with branches
        state.reset_tree_status(
            vec![NodeId::Section(RefSection::Tags), NodeId::Name("v1".into())],
            vec![vec![NodeId::Section(RefSection::Tags)]],
        );
        assert!(state.toggle_visual().unwrap_err().contains("Only branches"));
        // the picks stay through a reload, without those gone
        state.set_refs(&[&a, &tag], &[], &RefOrder::default(), &Head::None);
        assert_eq!(state.picked().names(), ["a"]);
        state.clear_picks();
        state.toggle_visual().unwrap();
        state.toggle_visual().unwrap();
        assert_eq!(state.picked().section(), Some(RefSection::Tags));
    }

    #[test]
    fn test_unborn_branch_row() {
        let main = Ref::Branch {
            name: "main".into(),
            target: "a".repeat(40).as_str().into(),
        };
        let mut state = RefListState::new(&[&main], &[], &RefOrder::default());
        // an orphan branch: git lists main alone, the checked-out one goes first and is marked
        let head = Head::Unborn {
            name: "fresh".into(),
        };
        state.set_head(&head);
        let names: Vec<&str> = state.visible_rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["fresh", "main"]);
        assert_eq!(state.head, Some(NodeId::Unborn));
        state.handle_move(UserEvent::NavigateUp);
        assert_eq!(state.selection(), RefSelection::Unborn);
        assert_eq!(state.selected_git_name(), None);
        // and stays selected through a reload
        state.set_refs(&[&main], &[], &RefOrder::default(), &head);
        assert_eq!(state.selection(), RefSelection::Unborn);
    }

    #[test]
    fn test_detached_head_row() {
        let target: CommitHash = "a".repeat(40).as_str().into();
        let branch = Ref::Branch {
            name: "main".into(),
            target: target.clone(),
        };
        let mut state = RefListState::new(&[&branch], &[], &RefOrder::default());
        state.set_head(&Head::Branch {
            name: "main".into(),
            target: "a".repeat(40).as_str().into(),
        });
        let names = |state: &RefListState| -> Vec<String> {
            state.visible_rows.iter().map(|r| r.name.clone()).collect()
        };
        assert!(!names(&state).iter().any(|n| n.starts_with("HEAD")));
        // only while detached, first in the branches, selecting the commit as a ref
        let head = Head::Detached { target };
        state.set_head(&head);
        assert!(names(&state).contains(&"HEAD (detached at aaaaaaa)".to_string()));
        state.handle_move(UserEvent::NavigateUp);
        let selection = RefSelection::DetachedHead;
        assert_eq!(state.selected_git_name().as_deref(), Some("HEAD"));
        assert_eq!(state.selection(), selection);
        // and stays selected through a reload
        state.set_refs(&[&branch], &[], &RefOrder::default(), &head);
        assert_eq!(state.selection(), selection);
    }

    // A tab of a stash's message is drawn as spaces: ratatui used to drop it.
    #[test]
    fn test_stash_message_tabs_drawn_as_spaces() {
        let stash = Ref::Stash {
            name: "stash@{0}".into(),
            message: "On main: a\tb".into(),
            target: "a".repeat(40).as_str().into(),
        };
        let mut state = RefListState::new(&[&stash], &[], &RefOrder::default());
        state.reset_tree_status(
            vec![
                NodeId::Section(RefSection::Stashes),
                NodeId::Name("stash@{0}".into()),
            ],
            vec![vec![NodeId::Section(RefSection::Stashes)]],
        );
        let buf = draw(&mut state, true);
        find_row(&buf, "a    b");
    }

    #[test]
    fn test_stash_picks_follow_their_stash() {
        let stash = |n: usize, c: char| Ref::Stash {
            name: format!("stash@{{{n}}}"),
            message: String::new(),
            target: c.to_string().repeat(40).as_str().into(),
        };
        let mut state = RefListState::new(&[&stash(0, 'a')], &[], &RefOrder::default());
        state.reset_tree_status(
            vec![
                NodeId::Section(RefSection::Stashes),
                NodeId::Name("stash@{0}".into()),
            ],
            vec![vec![NodeId::Section(RefSection::Stashes)]],
        );
        state.toggle_visual().unwrap();
        state.toggle_visual().unwrap();
        // a new stash takes stash@{0}, the picked one is stash@{1} now
        state.set_refs(
            &[&stash(0, 'b'), &stash(1, 'a')],
            &[],
            &RefOrder::default(),
            &Head::None,
        );
        assert_eq!(state.picked().names(), ["stash@{1}"]);
    }

    // A visual selection goes on through a reload, as in the commit list and the file trees: a
    // reload ended it, keeping the picks.
    #[test]
    fn test_visual_selection_goes_on_through_a_reload() {
        let tag = |name: &str| Ref::Tag {
            name: name.into(),
            target: "a".repeat(40).as_str().into(),
        };
        let order = RefOrder::default();
        let head = Head::Branch {
            name: "main".into(),
            target: "a".repeat(40).as_str().into(),
        };
        let main = Ref::Branch {
            name: "main".into(),
            target: "a".repeat(40).as_str().into(),
        };
        let (b, c, d, new) = (tag("b"), tag("c"), tag("d"), tag("a"));
        let mut state = RefListState::new(&[&main, &b, &c, &d], &[], &order);
        state.open_section(RefSection::Tags);
        select(&mut state, "b");
        state.toggle_visual().unwrap();
        state.handle_move(UserEvent::NavigateDown);
        assert_eq!(state.picked().names(), ["b", "c"]);
        // from the same tag, now a row further down
        state.set_refs(&[&main, &new, &b, &c, &d], &[], &order, &head);
        assert!(state.is_visual());
        state.handle_move(UserEvent::NavigateDown);
        assert_eq!(state.picked().names(), ["b", "c", "d"]);
        // it ends with the tag it started on
        state.set_refs(&[&main, &new, &c, &d], &[], &order, &head);
        assert!(!state.is_visual());
        assert_eq!(state.picked().names(), ["c", "d"]);
    }

    // Both ends of a visual selection follow their stashes: one pushed meanwhile takes stash@{0},
    // and would be picked, then dropped with the others.
    #[test]
    fn test_visual_selection_of_stashes_follows_them() {
        let stash = |n: usize, c: char| Ref::Stash {
            name: format!("stash@{{{n}}}"),
            message: String::new(),
            target: c.to_string().repeat(40).as_str().into(),
        };
        let order = RefOrder::default();
        let (a, b, c) = (stash(0, 'a'), stash(1, 'b'), stash(2, 'c'));
        let mut state = RefListState::new(&[&a, &b, &c], &[], &order);
        state.open_section(RefSection::Stashes);
        select(&mut state, "stash@{1}");
        state.toggle_visual().unwrap();
        state.handle_move(UserEvent::NavigateUp);
        assert_eq!(state.picked().len(), 2);
        let pushed = [stash(0, 'n'), stash(1, 'a'), stash(2, 'b'), stash(3, 'c')];
        let pushed: Vec<&Ref> = pushed.iter().collect();
        state.set_refs(&pushed, &[], &order, &Head::None);
        assert!(state.is_visual());
        let picked: HashSet<&str> = state.picked().names().iter().map(String::as_str).collect();
        assert_eq!(picked, HashSet::from(["stash@{1}", "stash@{2}"]));
    }

    #[test]
    fn test_remote_folders() {
        let remote = |name: &str| Ref::RemoteBranch {
            name: name.into(),
            target: "a".repeat(40).as_str().into(),
        };
        let refs = [
            remote("team/origin/main"),
            remote("team/origin/feature/x"),
            remote("origin/main"),
            remote("gone/main"),
        ];
        let refs: Vec<&Ref> = refs.iter().collect();
        let remotes = ["origin".to_string(), "team/origin".to_string()];
        let nodes = remotes_to_ref_tree_nodes(
            refs.iter().map(|r| r.name().to_string()).collect(),
            &remotes,
            None,
        );
        let tree = |nodes: &[RefTreeNode]| -> Vec<(String, String)> {
            nodes
                .iter()
                .map(|n| (n.identifier.name().unwrap().to_string(), n.name.clone()))
                .collect()
        };
        // a folder for each remote, named in full, then the branches of no remote known
        assert_eq!(
            tree(&nodes),
            [
                ("origin".into(), "origin".into()),
                ("team/origin".into(), "team/origin".into()),
                ("gone".into(), "gone".into()),
            ]
        );
        // the branches of a remote by their full names, in folders by the rest
        assert_eq!(
            tree(&nodes[1].children),
            [
                ("team/origin/feature".into(), "feature".into()),
                ("team/origin/main".into(), "main".into()),
            ]
        );
        assert_eq!(
            tree(&nodes[1].children[0].children),
            [("team/origin/feature/x".into(), "x".into())]
        );

        // a remote not fetched yet is still a folder, to edit or remove it
        let mut state = RefListState::new(&[], &["new".to_string()], &RefOrder::default());
        state.select_section(Toward::Next);
        assert!(matches!(
            state.selection(),
            RefSelection::Folder(RefSection::Remotes, name) if name == "new"
        ));
    }

    // Each section is a tab with rows of its own, which comes back on the row it was left on.
    #[test]
    fn test_tabs() {
        let target = || -> CommitHash { "a".repeat(40).as_str().into() };
        let branch = |name: &str| Ref::Branch {
            name: name.into(),
            target: target(),
        };
        let tag = |name: &str| Ref::Tag {
            name: name.into(),
            target: target(),
        };
        let refs = [branch("a"), branch("b"), branch("c"), tag("v1"), tag("v2")];
        let refs: Vec<&Ref> = refs.iter().collect();
        let remotes = ["origin".to_string()];
        let mut state = RefListState::new(&refs, &remotes, &RefOrder::default());
        let shown = |state: &RefListState| -> (Vec<String>, RefSelection) {
            let names = state.visible_rows.iter().map(|row| row.name.clone());
            (names.collect(), state.selection())
        };
        let on = |names: &[&str], selection| {
            let names = names.iter().map(|name| name.to_string()).collect();
            (names, selection)
        };
        let on_branch = |name: &str| {
            let selection = RefSelection::Ref(NamedRef::Branch(name.into()));
            on(&["a", "b", "c"], selection)
        };
        assert_eq!(shown(&state), on_branch("a"));
        state.handle_move(UserEvent::GoToBottom);
        // no further than the rows of the tab
        state.handle_move(UserEvent::NavigateDown);
        assert_eq!(shown(&state), on_branch("c"));
        // round both ways; a tab without rows is on its section
        state.select_section(Toward::Previous);
        let stashes = RefSelection::Section(RefSection::Stashes);
        assert_eq!(shown(&state), on(&[], stashes));
        // no key moves there, or breaks
        for event in [
            UserEvent::NavigateDown,
            UserEvent::HalfPageDown,
            UserEvent::GoToTop,
        ] {
            state.handle_move(event);
        }
        state.close_node();
        state.toggle_visual().unwrap();
        draw(&mut state, true);
        state.select_section(Toward::Next);
        assert_eq!(shown(&state), on_branch("c"));
        state.select_section(Toward::Next);
        let origin = RefSelection::Folder(RefSection::Remotes, "origin".into());
        assert_eq!(shown(&state), on(&["origin"], origin));
        state.open_section(RefSection::Tags);
        state.handle_move(UserEvent::NavigateDown);
        let tag = |name: &str| RefSelection::Ref(NamedRef::Tag(name.into()));
        assert_eq!(shown(&state), on(&["v1", "v2"], tag("v2")));

        // the row of the other tab is kept by a reload; gone, the one in its place is selected
        let refs = [
            branch("a"),
            branch("c"),
            Ref::Tag {
                name: "v1".into(),
                target: target(),
            },
        ];
        let refs: Vec<&Ref> = refs.iter().collect();
        state.set_refs(&refs, &remotes, &RefOrder::default(), &Head::None);
        assert_eq!(shown(&state), on(&["v1"], tag("v1")));
        state.open_section(RefSection::Branches);
        let c = RefSelection::Ref(NamedRef::Branch("c".into()));
        assert_eq!(shown(&state), on(&["a", "c"], c));

        // a search goes to the tab of its match
        state.start_search();
        for c in "v1".chars() {
            state
                .query_mut()
                .handle_key(ratatui::crossterm::event::KeyEvent::from(
                    ratatui::crossterm::event::KeyCode::Char(c),
                ));
        }
        state.search(
            SearchDirection::from(Toward::Next),
            SearchOptions::default(),
        );
        assert_eq!(shown(&state), on(&["v1"], tag("v1")));
    }

    // The checked-out branch is selected first, in its folders opened; a reload keeps the row
    // selected and the folders closed since.
    #[test]
    fn test_checked_out_branch_is_selected_first() {
        let branch = |name: &str| Ref::Branch {
            name: name.into(),
            target: "a".repeat(40).as_str().into(),
        };
        let refs = [branch("feat/deep/x"), branch("fix/y"), branch("main")];
        let refs: Vec<&Ref> = refs.iter().collect();
        let head = Head::Branch {
            name: "feat/deep/x".into(),
            target: "a".repeat(40).as_str().into(),
        };
        let mut state = RefListState::new(&refs, &[], &RefOrder::default());
        state.set_head(&head);
        let names = |state: &RefListState| -> Vec<String> {
            state.visible_rows.iter().map(|r| r.name.clone()).collect()
        };
        let x = RefSelection::Ref(NamedRef::Branch("feat/deep/x".into()));
        assert_eq!(state.selection(), x);
        assert_eq!(names(&state), ["feat", "deep", "x", "fix", "main"]);
        state.handle_move(UserEvent::GoToTop);
        state.close_node();
        state.handle_move(UserEvent::GoToBottom);
        state.set_refs(&refs, &[], &RefOrder::default(), &head);
        let main = RefSelection::Ref(NamedRef::Branch("main".into()));
        assert_eq!(state.selection(), main);
        assert_eq!(names(&state), ["feat", "fix", "main"]);
    }

    // Folders and remotes look like the folders of the file trees, unlike the refs.
    #[test]
    fn test_folders_look_like_the_file_trees() {
        let folded = Ref::Branch {
            name: "feature/one".into(),
            target: "a".repeat(40).as_str().into(),
        };
        let main = Ref::Branch {
            name: "main".into(),
            target: "a".repeat(40).as_str().into(),
        };
        let remotes = ["origin".to_string()];
        let mut state = RefListState::new(&[&folded, &main], &remotes, &RefOrder::default());
        let theme = ColorTheme::default();
        let mut color = |section, text: &str| {
            state.open_section(section);
            let buf = draw(&mut state, true);
            let y = find_row(&buf, text);
            buf[(column_of(&buf, y, text), y)].fg
        };
        let dir = theme.file_tree_dir_fg;
        assert_eq!(color(RefSection::Branches, "feature"), dir);
        assert_eq!(color(RefSection::Remotes, "origin"), dir);
        assert_eq!(color(RefSection::Branches, "main"), theme.fg);
    }

    // The title names the tab shown, the others by their icons, or what is picked, in which tab.
    #[test]
    fn test_title_of_the_tabs() {
        let branch = |name: &str| Ref::Branch {
            name: name.into(),
            target: "a".repeat(40).as_str().into(),
        };
        let (a, b) = (branch("a"), branch("b"));
        let mut state = RefListState::new(&[&a, &b], &[], &RefOrder::default());
        let icons = [BRANCH_ICON, REMOTE_BRANCH_ICON, TAG_ICON, STASH_ICON];
        let [_, remote, tag, stash] = icons;
        let has = |state: &mut RefListState, title: &str| {
            find_row(&draw(state, true), title);
        };
        has(
            &mut state,
            &format!("[1] Branches  {remote}  {tag}  {stash} "),
        );
        state.toggle_visual().unwrap();
        state.handle_move(UserEvent::NavigateDown);
        has(&mut state, " Branches  2 picked ");
        state.select_section(Toward::Previous);
        assert!(!state.is_visual());
        has(&mut state, " Stashes  2 in Branches ");
        // no room for it, down to nothing
        for (width, height) in (0..30).flat_map(|w| (0..4).map(move |h| (w, h))) {
            let area = Rect::new(0, 0, width, height);
            for picks in [true, false] {
                let mut state = RefListState::new(&[&a, &b], &[], &RefOrder::default());
                if picks {
                    state.toggle_visual().unwrap();
                }
                let list = RefList::new(test_ctx(), SidebarMode::Focused);
                list.render(area, &mut Buffer::empty(area), &mut state);
            }
        }
        state.clear_picks();
        has(
            &mut state,
            &format!("[1] {BRANCH_ICON}  {remote}  {tag}  Stashes "),
        );
    }

    // Tags in a folder are sorted as those at the top, newest version first: only the top was, the
    // others kept the order they came in.
    #[test]
    fn test_tags_in_folders_sorted_like_the_top() {
        let names = [
            "release/v1.0.0",
            "release/v3.0.0",
            "release/v10.0.0",
            "release/v2.0.0",
        ];
        let mut nodes = refs_to_ref_tree_nodes(names.iter().map(|n| n.to_string()).collect());
        sort_tag_tree_nodes(&mut nodes);
        let release: Vec<&str> = nodes[0].children.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(release, ["v10.0.0", "v3.0.0", "v2.0.0", "v1.0.0"]);
    }

    // `branch.sort` and `tag.sort` order the refs like git does, a folder where its first ref goes;
    // each unset, or one git refuses, leaves the order of the sidebar.
    #[test]
    fn test_order_follows_config() {
        use crate::{git::Repository, test_support::git::git};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = crate::test_support::git::GitRepository::new(path);
        repo.init();
        repo.commit("one", "2024-01-01");
        let current = git(path, &["branch", "--show-current"]);
        git(path, &["branch", "-m", current.trim(), "main"]);
        git(path, &["config", "remote.origin.url", "/nowhere"]);
        for name in ["old", "x/a", "x/new"] {
            git(path, &["branch", name]);
        }
        repo.commit("two", "2024-01-02");
        git(path, &["branch", "-f", "x/new"]);
        for name in ["b1.9", "b1.10"] {
            git(
                path,
                &["update-ref", &format!("refs/remotes/origin/{name}"), "HEAD"],
            );
            git(path, &["tag", name]);
        }
        let names = || {
            let repository = Repository::load(path, Default::default(), None).unwrap();
            let refs = repository.all_refs();
            let nodes = build_ref_tree_nodes(&refs, repository.remotes(), repository.ref_order());
            fn leaves(node: &RefTreeNode) -> Vec<String> {
                match &node.identifier {
                    NodeId::Name(name) if node.children.is_empty() => vec![name.clone()],
                    _ => node.children.iter().flat_map(leaves).collect(),
                }
            }
            [0, 1, 2].map(|section: usize| leaves(&nodes[section]).join(" "))
        };
        let unset = names();
        assert_eq!(unset[0], "x/a x/new main old");
        assert_eq!(unset[1..], ["origin/b1.10 origin/b1.9", "b1.10 b1.9"]);
        git(path, &["config", "branch.sort", "version:refname"]);
        let sorted = names();
        assert_eq!(sorted[0], "main old x/a x/new");
        assert_eq!(sorted[1..], ["origin/b1.9 origin/b1.10", "b1.10 b1.9"]);
        // the newest commit first, x where its newest branch is
        git(path, &["config", "branch.sort", "-committerdate"]);
        assert_eq!(names()[0], "main x/new x/a old");
        git(path, &["config", "tag.sort", "version:refname"]);
        assert_eq!(names()[2], "b1.9 b1.10");
        git(path, &["config", "tag.sort", "nonsense"]);
        assert_eq!(names()[2], unset[2]);
    }

    // The wheel scrolls the rows alone, the selection staying, even off them, as in every list:
    // the sidebar scrolled back to its selection, so it couldn't scroll past it.
    #[test]
    fn test_wheel_scrolls_past_the_selection() {
        let target = || -> CommitHash { "a".repeat(40).as_str().into() };
        let refs: Vec<Ref> = (0..40)
            .map(|i| Ref::Branch {
                name: format!("b{i:02}"),
                target: target(),
            })
            .collect();
        let refs: Vec<&Ref> = refs.iter().collect();
        let mut state = RefListState::new(&refs, &[], &RefOrder::default());
        select(&mut state, "b00");
        state.fit(Rect::new(0, 0, 20, 12), 0);
        let selected = state.selected.clone();
        for _ in 0..4 {
            state.handle_move(UserEvent::Wheel(3));
            state.fit(Rect::new(0, 0, 20, 12), 0);
        }
        assert_eq!(state.cursor.offset(), 12, "scrolled 4 times 3 rows");
        assert_eq!(state.selected, selected, "the selection stays");
        // and back up past it, to the top
        for _ in 0..5 {
            state.handle_move(UserEvent::Wheel(-3));
            state.fit(Rect::new(0, 0, 20, 12), 0);
        }
        assert_eq!(state.cursor.offset(), 0);
    }

    // v on zz, up to the feature folder and the folder collapsed: the selection goes on from zz,
    // keeping what it picked, rather than from the row zz was on, now a tag's.
    #[test]
    fn test_visual_selection_keeps_its_start_when_a_collapse_moves_it() {
        let target = || -> CommitHash { "a".repeat(40).as_str().into() };
        let branch = |name: String| Ref::Branch {
            name,
            target: target(),
        };
        let mut refs: Vec<Ref> = (0..20)
            .map(|i| branch(format!("feature/f{i:02}")))
            .chain([branch("zz".into())])
            .collect();
        refs.extend((0..30).map(|i| Ref::Tag {
            name: format!("v{i:02}"),
            target: target(),
        }));
        let refs: Vec<&Ref> = refs.iter().collect();
        let mut state = RefListState::new(&refs, &[], &RefOrder::default());
        select(&mut state, "feature");
        state.open_node();
        select(&mut state, "zz");
        state.toggle_visual().unwrap();
        state.handle_move(UserEvent::NavigateUp);
        state.handle_move(UserEvent::NavigateUp);
        // to the folder, then collapsed
        state.close_node();
        state.close_node();
        // the folder's branches, covered from the folder, stay picked though no longer shown
        assert!(state.is_visual());
        assert_eq!(state.picked().len(), 21);
        // down onto zz, where it started: no tag below it is picked
        state.handle_move(UserEvent::NavigateDown);
        assert!(state.is_visual());
        assert_eq!(state.picked().len(), 21);
    }

    #[test]
    fn test_visual_selection_ends_when_a_collapse_hides_its_start() {
        let branch = |name: String| Ref::Branch {
            name,
            target: "a".repeat(40).as_str().into(),
        };
        let mut refs: Vec<Ref> = (0..20)
            .map(|i| branch(format!("feature/f{i:02}")))
            .collect();
        refs.push(Ref::Tag {
            name: "v1".into(),
            target: "a".repeat(40).as_str().into(),
        });
        let refs: Vec<&Ref> = refs.iter().collect();
        let mut state = RefListState::new(&refs, &[], &RefOrder::default());
        select(&mut state, "feature");
        state.open_node();
        select(&mut state, "feature/f19");
        state.toggle_visual().unwrap();
        assert!(state.is_visual());

        // back to the folder, then collapse it
        state.close_node();
        state.close_node();
        assert!(
            !state.is_visual(),
            "the selection starts past the rows left"
        );
        assert_eq!(state.picked().len(), 20);
        // ended, it isn't said to stop again once out of the section
        state.handle_move(UserEvent::GoToBottom);
    }
}
