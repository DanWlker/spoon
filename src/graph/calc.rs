use std::{cmp::Reverse, collections::BTreeMap, ops::Range, sync::Arc};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    background::Cancel,
    git::{Commit, CommitHash, Ref, Repository},
};

type CommitPosMap<'a> = FxHashMap<&'a CommitHash, (usize, usize)>;

#[derive(Debug)]
pub struct Graph<'a> {
    pub commits: Vec<&'a Commit>,
    pub layout: GraphLayout,
}

// Whether a merge commit shows the commits it brought in, see `GraphLayout::calc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fold {
    Folded,
    Unfolded,
}

// The parents and children of the commits shown: a folded merge has its first parent only, and
// the commits it brought in are left out, even those a branch or tag points at, unless a commit
// shown still reaches them; the checked-out commit always stays.
struct Links<'a, 'f> {
    repository: &'a Repository,
    folded: &'f FxHashSet<CommitHash>,
    // None for all
    shown: Option<FxHashSet<&'a CommitHash>>,
}

impl<'a, 'f> Links<'a, 'f> {
    fn new(repository: &'a Repository, folded: &'f FxHashSet<CommitHash>) -> Self {
        let mut links = Links {
            repository,
            folded,
            shown: None,
        };
        if folded.is_empty() {
            return links;
        }
        // from the commits with no children and the checked-out one, which stay shown
        let head = repository.head_commit();
        let mut stack: Vec<&CommitHash> = repository
            .all_commits()
            .iter()
            .map(|c| &c.commit_hash)
            .filter(|&h| repository.children_hash(h).is_empty() || head.as_ref() == Some(h))
            .collect();
        let mut shown = FxHashSet::default();
        while let Some(hash) = stack.pop() {
            if repository.commit(hash).is_some() && shown.insert(hash) {
                stack.extend(links.parents_hash(hash));
            }
        }
        links.shown = Some(shown);
        links
    }

    fn is_shown(&self, hash: &CommitHash) -> bool {
        self.shown.as_ref().is_none_or(|shown| shown.contains(hash))
    }

    // Borrowed, without allocating: asked for each commit, several times, see `Graph::of`.
    fn parents_hash(&self, hash: &CommitHash) -> &'a [CommitHash] {
        let parents = self.repository.parents_hash(hash);
        match self.folded.contains(hash) {
            true => &parents[..parents.len().min(1)],
            false => parents,
        }
    }

    fn children_hash<'h>(
        &self,
        hash: &'h CommitHash,
    ) -> impl Iterator<Item = &'a CommitHash> + use<'a, 'h, '_> {
        self.repository
            .children_hash(hash)
            .iter()
            .filter(move |c| self.is_shown(c) && self.parents_hash(c).contains(hash))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Edge {
    pub edge_type: EdgeType,
    pub pos_x: usize,
    // the branch whose line it is part of, see `GraphLayout::branches`
    pub branch: usize,
}

impl Edge {
    pub fn new(edge_type: EdgeType, pos_x: usize, branch: usize) -> Self {
        Self {
            edge_type,
            pos_x,
            branch,
        }
    }

    // What the edges of a row are drawn in the order of: branch by branch.
    pub fn draw_order(&self) -> (usize, usize, EdgeType) {
        (self.branch, self.pos_x, self.edge_type)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeType {
    Vertical,    // │
    Horizontal,  // ─
    Up,          // ╵
    Down,        // ╷
    Left,        // ╴
    Right,       // ╶
    RightTop,    // ╮
    RightBottom, // ╯
    LeftTop,     // ╭
    LeftBottom,  // ╰
}

impl EdgeType {
    pub fn is_vertically_related(&self) -> bool {
        matches!(self, EdgeType::Vertical | EdgeType::Up | EdgeType::Down)
    }
}

// The `folded` merges hiding `target`, which unfolded show it: those it was brought in by; none when
// it is shown, or not loaded.
pub fn merges_hiding(
    repository: &Repository,
    folded: &FxHashSet<CommitHash>,
    target: &CommitHash,
) -> Vec<CommitHash> {
    if repository.commit(target).is_none() || Links::new(repository, folded).is_shown(target) {
        return vec![];
    }
    // the commits reaching it: it and its descendants
    let mut reaching = FxHashSet::default();
    let mut stack = vec![target];
    while let Some(hash) = stack.pop() {
        if reaching.insert(hash) {
            stack.extend(repository.children_hash(hash));
        }
    }
    folded
        .iter()
        .filter(|merge| {
            let parents = repository.parents_hash(merge);
            parents.iter().skip(1).any(|p| reaching.contains(p))
        })
        .cloned()
        .collect()
}

// The graph of the commits loaded, the `folded` merges without the commits they brought in.
#[cfg(test)]
pub fn calc_graph<'a>(
    repository: &'a Repository,
    primary_branch: Option<&str>,
    folded: &FxHashSet<CommitHash>,
) -> Graph<'a> {
    Graph::of(
        repository,
        GraphLayout::calc(repository, primary_branch, folded, &Cancel::default())
            .expect("laid out, never cancelled"),
    )
}

// The graph laid out, owning what it holds, so a repository reloaded on another thread is laid out
// there too, its maps of 100k commits included; `Graph::of` makes it the graph of that repository.
#[derive(Debug, Default)]
pub struct GraphLayout {
    // the commits shown by row, by their index in the repository's, see `Repository::all_commits`
    // for work on another thread, which can't borrow the commits
    pub rows: Arc<[usize]>,
    // of the repository laid out, which `Graph::of` checks
    commit_count: usize,
    // the column and row of each
    pub positions: FxHashMap<CommitHash, (usize, usize)>,
    pub edges: GraphEdges,
    pub max_pos_x: usize,
    // numbered column by column, down each: lines drawn in this order cover those left of them
    branches: Vec<Branch>,
    // the branch of the commit on each row
    pub branch_of: Vec<usize>,
    pub warning: Option<String>,
    // the merge commits shown, those with two parents or more loaded
    pub merges: FxHashMap<CommitHash, Fold>,
    // the merges it was laid out with folded, of those the repository has, as the app keeps them
    pub folded: FxHashSet<CommitHash>,
}

impl GraphLayout {
    // None once `cancel` says so, like a layout for merges folded before others were: it stops
    // partway, every few thousand rows.
    pub fn calc(
        repository: &Repository,
        primary_branch: Option<&str>,
        folded: &FxHashSet<CommitHash>,
        cancel: &Cancel,
    ) -> Option<Self> {
        let links = Links::new(repository, folded);
        let all = repository.all_commits();
        let rows: Vec<usize> = (0..all.len())
            .filter(|&index| links.is_shown(&all[index].commit_hash))
            .collect();
        let commits: Vec<&Commit> = rows.iter().map(|&index| &*all[index]).collect();

        let (primary_spine, warning) = primary_branch_spine(&commits, &links, primary_branch);
        // the first column is the primary branch's when it is shown
        let min_col = if primary_spine.is_empty() { 0 } else { 1 };
        let commit_pos_map =
            calc_commit_positions(&commits, &links, &primary_spine, min_col, cancel)?;
        let (branches, branch_of) = calc_branches(&commit_pos_map, &commits, &links, cancel)?;
        let (edges, max_pos_x) = calc_edges(
            &commit_pos_map,
            &commits,
            &links,
            &branch_of,
            min_col,
            cancel,
        )?;
        // a stash has parents not loaded
        let merges = commits
            .iter()
            .filter(|c| {
                let parents = repository.parents_hash(&c.commit_hash);
                parents
                    .iter()
                    .filter(|p| repository.commit(p).is_some())
                    .count()
                    > 1
            })
            .map(|c| {
                let fold = if folded.contains(&c.commit_hash) {
                    Fold::Folded
                } else {
                    Fold::Unfolded
                };
                (c.commit_hash.clone(), fold)
            })
            .collect();
        let positions = commit_pos_map
            .into_iter()
            .map(|(hash, position)| (hash.clone(), position))
            .collect();
        Some(GraphLayout {
            rows: rows.into(),
            commit_count: all.len(),
            positions,
            edges,
            max_pos_x,
            branches,
            branch_of,
            warning,
            merges,
            folded: folded
                .iter()
                .filter(|merge| repository.commit(merge).is_some())
                .cloned()
                .collect(),
        })
    }
}

// Commits following each other by their first parents in one column: a branch as the graph draws it.
#[derive(Debug)]
struct Branch {
    pos_x: usize,
    // the rows its line goes from and to: of the newest merge of it, and of the commit it started
    // from, the last possible when that isn't loaded
    top: usize,
    bottom: usize,
    // what its color is picked by, see `GraphLayout::branch_colors`: its oldest commit, or its column
    // when it isn't known to start anywhere, like the main branch
    seed: usize,
}

impl GraphLayout {
    // The color of each branch of `branches`, of a palette of `palette` colors: not that of the
    // branch before it in its column, and of the others the one whose lines are the farthest,
    // those to its right picking after it. Where several are as good, its oldest commit tells, so
    // it keeps its color as commits are made above it.
    pub fn branch_colors(&self, palette: usize) -> Vec<usize> {
        let mut colors: Vec<usize> = Vec::with_capacity(self.branches.len());
        let mut distances = vec![usize::MAX; palette];
        for (index, branch) in self.branches.iter().enumerate() {
            distances.fill(usize::MAX);
            if index > 0 && self.branches[index - 1].pos_x == branch.pos_x {
                distances[colors[index - 1]] = 0;
            }
            // farther ones don't matter: as many columns as colors are told apart
            for distance in 1..palette.min(branch.pos_x + 1) {
                let pos_x = branch.pos_x - distance;
                let first =
                    (self.branches).partition_point(|b| (b.pos_x, b.bottom) < (pos_x, branch.top));
                let beside = self.branches[first..]
                    .iter()
                    .take_while(|b| b.pos_x == pos_x && b.top <= branch.bottom);
                for (_, &color) in beside.zip(&colors[first..]) {
                    distances[color] = distances[color].min(distance);
                }
            }
            let color = (0..palette)
                .map(|i| (branch.seed + i) % palette)
                .min_by_key(|&color| Reverse(distances[color]))
                .expect("the palette has a color");
            colors.push(color);
        }
        colors
    }
}

impl<'a> Graph<'a> {
    // The graph of `repository` as `layout`, laid out from it.
    pub fn of(repository: &'a Repository, layout: GraphLayout) -> Self {
        // a bug pairing it with another repository shows its rows at other commits
        let all = repository.all_commits();
        let mismatch = "laid out from another repository";
        assert_eq!(all.len(), layout.commit_count, "{mismatch}");
        let commits: Vec<&Commit> = layout.rows.iter().map(|&index| &*all[index]).collect();
        for row in [0, commits.len().saturating_sub(1)]
            .into_iter()
            .filter(|&row| row < commits.len())
        {
            let at = layout.positions.get(&commits[row].commit_hash).map(|p| p.1);
            assert_eq!(at, Some(row), "{mismatch}");
        }
        Graph { commits, layout }
    }
}

fn find_primary_branch_tip<'a>(
    repository: &'a Repository,
    primary_branch: &str,
) -> Option<&'a CommitHash> {
    repository.all_refs().into_iter().find_map(|r| match r {
        Ref::Branch { name, target } if name == primary_branch => Some(target),
        _ => None,
    })
}

fn primary_branch_spine<'a>(
    commits: &[&'a Commit],
    links: &Links<'a, '_>,
    primary_branch: Option<&str>,
) -> (FxHashSet<&'a CommitHash>, Option<String>) {
    let Some(branch) = primary_branch else {
        return (FxHashSet::default(), None);
    };

    let Some(tip) = find_primary_branch_tip(links.repository, branch) else {
        let msg = format!("Primary branch '{branch}' could not be resolved");
        return (FxHashSet::default(), Some(msg));
    };

    if !commits.iter().any(|c| &c.commit_hash == tip) {
        let msg = format!("Primary branch '{branch}' tip is not included in the loaded commits");
        return (FxHashSet::default(), Some(msg));
    }

    let mut spine = FxHashSet::default();
    let mut current = Some(tip);

    while let Some(hash) = current {
        spine.insert(hash);
        let parents = links.parents_hash(hash);
        current = parents.first();
    }

    (spine, None)
}

fn calc_commit_positions<'a>(
    commits: &[&'a Commit],
    links: &Links<'a, '_>,
    primary_spine: &FxHashSet<&'a CommitHash>,
    min_col: usize,
    cancel: &Cancel,
) -> Option<CommitPosMap<'a>> {
    let repository = links.repository;
    let mut commit_pos_map: CommitPosMap = FxHashMap::default();
    let mut commit_line_state: Vec<Option<&CommitHash>> = vec![None; min_col];
    let mut detour_columns: FxHashMap<usize, &Commit> = FxHashMap::default();

    let has_merged_tip = |merge: &Commit| {
        let Some(tip) = links.parents_hash(&merge.commit_hash).get(1) else {
            return false;
        };
        let mut children = links.children_hash(tip);
        repository.commit(tip).is_some()
            && !primary_spine.contains(tip)
            && children.next() == Some(&merge.commit_hash)
            && children.next().is_none()
    };

    for (pos_y, commit) in commits.iter().enumerate() {
        if stopped(pos_y, cancel) {
            return None;
        }
        let hash = &commit.commit_hash;

        // Release all first-parent lines, inheriting the leftmost column.
        let inherited_x = links
            .children_hash(hash)
            .filter_map(|child| {
                let (x, y) = commit_pos_map[child];
                if commits[y].parent_commit_hashes[0] != *hash {
                    return None;
                }
                commit_line_state[x] = None;
                Some(x)
            })
            .min();

        let pos_x = if primary_spine.contains(hash) {
            0
        } else if let Some(x) = inherited_x {
            x
        } else {
            // Unmerged tips can take any vacancy. Merged tips can only reuse
            // a column reserved for them at their first merge.
            let slot = links.children_hash(hash).next().map(|_| hash);
            (min_col..commit_line_state.len())
                .find(|&x| commit_line_state[x] == slot)
                .unwrap_or(commit_line_state.len())
        };
        if pos_x == commit_line_state.len() {
            commit_line_state.push(Some(hash));
        } else {
            commit_line_state[pos_x] = Some(hash);
        }

        // Stop protecting a detour once it reaches its parent or a tip takes its column.
        detour_columns
            .retain(|&x, parent| &parent.commit_hash != hash && commit_line_state[x].is_none());

        // Reserve a vacant column where a merged branch first appears on screen.
        // Allocate new columns only at the tip to preserve the order of parallel branches.
        for parent in links.parents_hash(hash).iter().skip(1) {
            let Some(parent_commit) = repository.commit(parent) else {
                continue;
            };
            if links.children_hash(parent).next() != Some(hash) {
                continue;
            }
            let mut vacant =
                (min_col..commit_line_state.len()).filter(|&x| commit_line_state[x].is_none());
            let mut clear = vacant.clone().filter(|x| !detour_columns.contains_key(x));
            if links
                .children_hash(parent)
                .any(|child| links.parents_hash(child).first() == Some(parent))
            {
                // A first-parent child between this merge and its parent can
                // force a detour. Keep the rightmost vacancy clear so other
                // branches can still take the leftmost columns.
                if let Some(x) = clear.next_back() {
                    detour_columns.insert(x, parent_commit);
                }
            } else if !primary_spine.contains(parent) {
                // A sync that ends at another merge can hand its column to
                // that merge's tip. Keep it clear across intervening merges.
                let can_reuse =
                    |x: &usize| !detour_columns.get(x).copied().is_some_and(has_merged_tip);
                if let Some(x) = clear.next().or_else(|| vacant.find(can_reuse)) {
                    commit_line_state[x] = Some(parent);
                }
            }
        }

        commit_pos_map.insert(hash, (pos_x, pos_y));
    }

    Some(commit_pos_map)
}

// The branches of the graph, see `GraphLayout::branches`, and that of each row.
fn calc_branches(
    commit_pos_map: &CommitPosMap,
    commits: &[&Commit],
    links: &Links,
    cancel: &Cancel,
) -> Option<(Vec<Branch>, Vec<usize>)> {
    // down each column
    let mut columns: Vec<Vec<Branch>> = Vec::new();
    let mut places = Vec::with_capacity(commits.len());
    for (pos_y, commit) in commits.iter().enumerate() {
        if stopped(pos_y, cancel) {
            return None;
        }
        let hash = &commit.commit_hash;
        let (pos_x, _) = commit_pos_map[hash];
        if pos_x >= columns.len() {
            columns.resize_with(pos_x + 1, Vec::new);
        }
        let column = &mut columns[pos_x];
        // the column is left to a branch down to the commit it started from, so its next commit is
        // the next one there; the last one so far is where it ends, until told below
        match column.last_mut() {
            Some(branch) if commits[branch.bottom].parent_commit_hashes.first() == Some(hash) => {
                branch.bottom = pos_y;
            }
            _ => {
                let children = links
                    .children_hash(hash)
                    .map(|child| commit_pos_map[child].1);
                column.push(Branch {
                    pos_x,
                    top: children.min().unwrap_or(pos_y),
                    bottom: pos_y,
                    seed: pos_x,
                });
            }
        }
        places.push((pos_x, column.len() - 1));
    }
    for branch in columns.iter_mut().flatten() {
        let oldest = commits[branch.bottom];
        let Some(parent) = oldest.parent_commit_hashes.first() else {
            continue;
        };
        branch.bottom = match commit_pos_map.get(parent) {
            Some(&(_, parent_y)) => {
                branch.seed = (oldest.commit_hash.as_str().bytes())
                    .fold(0, |seed, b| seed.wrapping_mul(31).wrapping_add(b.into()));
                parent_y
            }
            None => usize::MAX,
        };
    }
    let firsts: Vec<usize> = columns
        .iter()
        .scan(0, |next, column| {
            Some(std::mem::replace(next, *next + column.len()))
        })
        .collect();
    let branch_of = places.iter().map(|&(x, i)| firsts[x] + i).collect();
    Some((columns.into_iter().flatten().collect(), branch_of))
}

// Whether the layout stops at row `y`, looked at every few thousand rows, see `GraphLayout::calc`.
fn stopped(y: usize, cancel: &Cancel) -> bool {
    y.is_multiple_of(4096) && cancel.is_cancelled()
}

// The rows of chunk of rows the vertical runs are found by, see `GraphEdges`.
const CHUNK: usize = 64;

// The line of a lane from a commit up to its child, over the rows from the child's to the one above
// the commit's: vertical on all but the first, where the child's edge ends it. A commit whose parent
// isn't loaded has one going down instead, from its own row to the last. One run rather than an
// edge per row, which in a big history are millions.
#[derive(Debug, Clone)]
struct VerticalRun {
    rows: Range<usize>,
    pos_x: usize,
    branch: usize,
    // the row of the commit the line belongs to, its lower end, as merge lines detour around other
    // commits' lines
    parent: usize,
}

// The edges of the rows of the graph: those within a row, and the vertical runs crossing rows,
// found by the chunks of `CHUNK` rows they cross. See `at` for those of a row.
#[derive(Debug, Default)]
pub struct GraphEdges {
    rows: Vec<Vec<Edge>>,
    runs: Vec<VerticalRun>,
    // the runs crossing each chunk of rows, by their index
    chunks: Vec<Vec<usize>>,
}

impl GraphEdges {
    fn new(rows: usize) -> Self {
        GraphEdges {
            rows: vec![Vec::new(); rows],
            runs: Vec::new(),
            chunks: vec![Vec::new(); rows.div_ceil(CHUNK)],
        }
    }

    // An edge within `row`; a vertical one over rows is a run, see `push_run`.
    fn push(&mut self, row: usize, edge: Edge) {
        self.rows[row].push(edge);
    }

    // A line of `pos_x` over `rows`, see `VerticalRun`.
    fn push_run(&mut self, rows: Range<usize>, pos_x: usize, branch: usize, parent: usize) {
        if rows.is_empty() {
            return;
        }
        let index = self.runs.len();
        for chunk in &mut self.chunks[rows.start / CHUNK..=(rows.end - 1) / CHUNK] {
            chunk.push(index);
        }
        self.runs.push(VerticalRun {
            rows,
            pos_x,
            branch,
            parent,
        });
    }

    // The runs crossing some of `rows`, each once.
    fn runs_crossing(&self, rows: Range<usize>) -> impl Iterator<Item = &VerticalRun> + '_ {
        let chunks = match rows.is_empty() {
            true => 0..0,
            false => rows.start / CHUNK..(rows.end - 1) / CHUNK + 1,
        };
        chunks.flat_map(move |chunk| {
            let rows = rows.clone();
            self.chunks[chunk].iter().filter_map(move |&index| {
                let run = &self.runs[index];
                let start = run.rows.start.max(rows.start);
                let crosses = start < run.rows.end.min(rows.end);
                // in the first chunk the run and `rows` share, not again in the next ones
                (crosses && start / CHUNK == chunk).then_some(run)
            })
        })
    }

    // The edges of `row`, sorted and without repeats, to draw it.
    pub fn at(&self, row: usize) -> Vec<Edge> {
        let runs = self
            .runs_crossing(row..row + 1)
            .filter(|run| run.rows.start != row)
            .map(|run| Edge::new(EdgeType::Vertical, run.pos_x, run.branch));
        let mut edges: Vec<Edge> = self.rows[row].iter().copied().chain(runs).collect();
        edges.sort_by_key(Edge::draw_order);
        edges.dedup();
        edges
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.rows.len()
    }
}

struct MergeDetour {
    parent: (usize, usize),
    // Filtering the repository's children preserves display order, topmost first.
    children: Vec<(usize, usize)>,
}

impl MergeDetour {
    // A column that works for the longest connection also works for all shorter ones.
    fn top_child(&self) -> (usize, usize) {
        self.children[0]
    }
}

fn calc_edges(
    commit_pos_map: &CommitPosMap,
    commits: &[&Commit],
    links: &Links,
    branch_of: &[usize],
    min_col: usize,
    cancel: &Cancel,
) -> Option<(GraphEdges, usize)> {
    let mut edges = GraphEdges::new(commits.len());
    let mut last_commit_y = Vec::new();
    let mut detours = Vec::new();

    // Draw first-parent lines and direct merges before routing any detours.
    for commit in commits {
        let hash = &commit.commit_hash;
        let parent = commit_pos_map[hash];
        let (pos_x, pos_y) = parent;
        if stopped(pos_y, cancel) {
            return None;
        }
        if pos_x >= last_commit_y.len() {
            last_commit_y.resize(pos_x + 1, None);
        }

        let mut blocked_children = Vec::new();
        for child_hash in links.children_hash(hash) {
            let child = commit_pos_map[child_hash];
            let (line_x, branch) = if commits[child.1].parent_commit_hashes[0] == *hash {
                (child.0, branch_of[child.1])
            } else if last_commit_y[pos_x].is_some_and(|y| y > child.1) {
                // A reused column is either inherited from a first-parent child
                // or reserved at the first merge. Only an intervening commit in
                // that column can block a direct merge.
                blocked_children.push(child);
                continue;
            } else {
                (pos_x, branch_of[pos_y])
            };
            draw_connections(&mut edges, parent, &[child], line_x, branch);
        }
        last_commit_y[pos_x] = Some(pos_y);
        if !blocked_children.is_empty() {
            detours.push(MergeDetour {
                parent,
                children: blocked_children,
            });
        }

        // Continue to the bottom when max_count excludes the first parent.
        if commit
            .parent_commit_hashes
            .first()
            .is_some_and(|parent| !commit_pos_map.contains_key(parent))
        {
            edges.push(pos_y, Edge::new(EdgeType::Down, pos_x, branch_of[pos_y]));
            edges.push_run(pos_y..commits.len(), pos_x, branch_of[pos_y], pos_y);
        }
    }

    let commit_width = last_commit_y.len();
    let mut max_pos_x = commit_width.saturating_sub(1);
    // the rows of each lane's commits, in order, to tell one between two rows in no time
    let mut lane_rows: Vec<Vec<usize>> = vec![Vec::new(); commit_width];
    for (y, c) in commits.iter().enumerate() {
        lane_rows[commit_pos_map[&c.commit_hash].0].push(y);
    }
    let mut remaining = detours.as_slice();
    while let Some(last) = remaining.last() {
        // Detours are in parent row order. Walk up to find the whole group of
        // overlapping spans so a change in routing stays local to that group.
        let mut start = remaining.len() - 1;
        let mut top = last.top_child().1;
        while start > 0 && remaining[start - 1].parent.1 > top {
            start -= 1;
            top = top.min(remaining[start].top_child().1);
        }
        let (rest, group) = remaining.split_at(start);
        remaining = rest;

        let columns = detour_columns(group, commit_width, min_col, &lane_rows, &edges);
        for (detour, line_x) in group.iter().zip(columns) {
            draw_connections(
                &mut edges,
                detour.parent,
                &detour.children,
                line_x,
                branch_of[detour.parent.1],
            );
            max_pos_x = max_pos_x.max(line_x);
        }
    }

    Some((edges, max_pos_x))
}

// The columns for the merge lines of `group`, overlapping each other, that can't go straight up
// their parent's column, each clear of the commits and the other lines over its rows.
fn detour_columns(
    group: &[MergeDetour],
    commit_width: usize,
    min_col: usize,
    lane_rows: &[Vec<usize>],
    edges: &GraphEdges,
) -> Vec<usize> {
    // Commit positions and direct edges are the same for every routing order.
    let blocked: Vec<Vec<bool>> = group
        .iter()
        .map(|detour| {
            let (parent_y, child_y) = (detour.parent.1, detour.top_child().1);
            let between = (child_y + 1)..parent_y;
            // the column of the primary branch is left to it, and those with a commit between
            let mut occupied: Vec<bool> = lane_rows
                .iter()
                .enumerate()
                .map(|(x, ys)| {
                    let first = ys.partition_point(|y| *y < between.start);
                    x < min_col || ys.get(first).is_some_and(|y| *y < between.end)
                })
                .collect();
            // the lines of other commits over these rows, their ends included when they face
            // the rows between
            for run in edges
                .runs_crossing(child_y..parent_y)
                .filter(|run| run.parent != parent_y)
            {
                occupied[run.pos_x] = true;
            }
            occupied
        })
        .collect();

    let assign = |order: &[usize]| {
        let mut spans = vec![BTreeMap::new(); commit_width];
        let mut columns = vec![0; group.len()];
        for &i in order {
            let (parent_x, parent_y) = group[i].parent;
            let (child_x, child_y) = group[i].top_child();

            // Spans in a column are disjoint. Check the last one starting before
            // this parent, even when detours are assigned out of row order.
            let line_x = (0..spans.len())
                .filter(|&x| x >= commit_width || !blocked[i][x])
                .filter(|&x| {
                    spans[x]
                        .range(..parent_y)
                        .next_back()
                        .is_none_or(|(_, &end)| end <= child_y)
                })
                .min_by_key(|&x| (x.abs_diff(parent_x) + x.abs_diff(child_x), x))
                .unwrap_or(spans.len());
            if line_x == spans.len() {
                spans.push(BTreeMap::new());
            }
            spans[line_x].insert(child_y, parent_y);
            columns[i] = line_x;
        }
        // Unrelated branches can make the graph wider than this group.
        // Compare only the rightmost column the detours actually use.
        let rightmost = columns.iter().copied().max().expect("a group has a detour");
        (rightmost, columns)
    };

    let mut order: Vec<_> = (0..group.len()).collect();
    let mut best = assign(&order);
    if group.len() > 1 {
        order.reverse();
        let reverse = assign(&order);
        if reverse.0 < best.0 {
            best = reverse;
        }
    }

    // Both parent orders can split a column needed by a longer connection.
    // Give the longest spans first choice, keeping the earlier plans on ties.
    if group.len() > 2 {
        order.sort_unstable_by_key(|&i| {
            let detour = &group[i];
            (Reverse(detour.parent.1 - detour.top_child().1), i)
        });
        let longest_first = assign(&order);
        if longest_first.0 < best.0 {
            best = longest_first;
        }
    }
    best.1
}

// The lines from the commit at `parent` up to its `children`, topmost first, going vertically in
// column `line_x`, as part of `branch`: one line, the children joining it.
fn draw_connections(
    edges: &mut GraphEdges,
    parent: (usize, usize),
    children: &[(usize, usize)],
    line_x: usize,
    branch: usize,
) {
    let mut draw_endpoint = |(x, y): (usize, usize), straight, left_corner, right_corner| {
        if line_x == x {
            edges.push(y, Edge::new(straight, x, branch));
            return;
        }
        let (side, corner) = if line_x < x {
            (EdgeType::Left, left_corner)
        } else {
            (EdgeType::Right, right_corner)
        };
        edges.push(y, Edge::new(side, x, branch));
        for x in (x.min(line_x) + 1)..x.max(line_x) {
            edges.push(y, Edge::new(EdgeType::Horizontal, x, branch));
        }
        edges.push(y, Edge::new(corner, line_x, branch));
    };

    draw_endpoint(
        parent,
        EdgeType::Up,
        EdgeType::LeftBottom,
        EdgeType::RightBottom,
    );
    for &child in children {
        draw_endpoint(child, EdgeType::Down, EdgeType::LeftTop, EdgeType::RightTop);
    }
    edges.push_run(children[0].1..parent.1, line_x, branch, parent.1);
}

#[cfg(test)]
mod tests {
    use super::*;

    // Runs ending, starting or crossing at the edges of the chunks are found on each of their
    // rows, once, by a row and by a range of rows.
    #[test]
    fn test_runs_across_chunks() {
        let runs = [0..200, 63..65, 64..128, 127..129, 128..129, 10..11];
        let mut edges = GraphEdges::new(200);
        for (x, rows) in runs.iter().enumerate() {
            edges.push_run(rows.clone(), x, x, rows.end);
        }
        for row in 0..200 {
            let expected: Vec<usize> = (0..runs.len())
                .filter(|&x| runs[x].contains(&row))
                .collect();
            let mut found: Vec<usize> =
                edges.runs_crossing(row..row + 1).map(|r| r.pos_x).collect();
            found.sort_unstable();
            assert_eq!(found, expected, "row {row}");
        }
        for range in [60..140, 0..200, 64..65, 127..128, 199..200] {
            let mut found: Vec<usize> = edges
                .runs_crossing(range.clone())
                .map(|r| r.pos_x)
                .collect();
            found.sort_unstable();
            let expected: Vec<usize> = (0..runs.len())
                .filter(|&x| runs[x].start < range.end && range.start < runs[x].end)
                .collect();
            assert_eq!(found, expected, "rows {range:?}");
        }
    }
}
