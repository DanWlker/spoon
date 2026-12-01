use std::{ops::Range, sync::Arc};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    background::Cancel,
    git::{Commit, CommitHash, Ref, Repository},
};

type CommitPosMap<'a> = FxHashMap<&'a CommitHash, (usize, usize)>;

#[derive(Debug)]
pub struct Graph<'a> {
    pub commits: Vec<&'a Commit>,
    // the same, by their index in the repository's, see `Repository::all_commits`: for work on
    // another thread, which can't borrow them
    pub rows: Arc<[usize]>,
    // the column and row of each commit shown, see `GraphLayout`
    pub commit_pos_map: FxHashMap<CommitHash, (usize, usize)>,
    pub edges: GraphEdges,
    pub max_pos_x: usize,
    pub warning: Option<String>,
    // the merge commits shown, those with two parents or more loaded, see `GraphLayout::calc`
    pub merges: FxHashMap<CommitHash, Fold>,
    // the merges it was laid out with folded, see `GraphLayout::folded`
    pub folded: FxHashSet<CommitHash>,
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
            .filter(|h| repository.children_hash(h).is_empty() || head.as_ref() == Some(*h))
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
    pub associated_line_pos_x: usize,
}

impl Edge {
    pub fn new(edge_type: EdgeType, pos_x: usize, line_pos_x: usize) -> Self {
        Self {
            edge_type,
            pos_x,
            associated_line_pos_x: line_pos_x,
        }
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
#[derive(Debug)]
pub struct GraphLayout {
    // the commits shown by row, by their index in the repository's, see `Repository::all_commits`
    rows: Vec<usize>,
    // of the repository laid out, which `Graph::of` checks
    commit_count: usize,
    // the column and row of each
    positions: FxHashMap<CommitHash, (usize, usize)>,
    edges: GraphEdges,
    max_pos_x: usize,
    warning: Option<String>,
    // the merge commits shown
    merges: FxHashMap<CommitHash, Fold>,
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
        let commits: Vec<&Commit> = rows.iter().map(|&index| &all[index]).collect();

        let (primary_spine, warning) = primary_branch_spine(&commits, &links, primary_branch);
        // the first column is the primary branch's when it is shown
        let min_col = if primary_spine.is_empty() { 0 } else { 1 };
        let commit_pos_map =
            calc_commit_positions(&commits, &links, &primary_spine, min_col, cancel)?;
        let (edges, max_pos_x) = calc_edges(&commit_pos_map, &commits, &links, min_col, cancel)?;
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
            rows,
            commit_count: all.len(),
            positions,
            edges,
            max_pos_x,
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

impl<'a> Graph<'a> {
    // The graph of `repository` as `layout`, laid out from it.
    pub fn of(repository: &'a Repository, layout: GraphLayout) -> Self {
        // a bug pairing it with another repository shows its rows at other commits
        let all = repository.all_commits();
        let mismatch = "laid out from another repository";
        assert_eq!(all.len(), layout.commit_count, "{mismatch}");
        let commits: Vec<&Commit> = layout.rows.iter().map(|&index| &all[index]).collect();
        for row in [0, commits.len().saturating_sub(1)]
            .into_iter()
            .filter(|&row| row < commits.len())
        {
            let at = layout.positions.get(&commits[row].commit_hash).map(|p| p.1);
            assert_eq!(at, Some(row), "{mismatch}");
        }
        Graph {
            commits,
            rows: layout.rows.into(),
            commit_pos_map: layout.positions,
            edges: layout.edges,
            max_pos_x: layout.max_pos_x,
            warning: layout.warning,
            merges: layout.merges,
            folded: layout.folded,
        }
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
    let mut commit_pos_map: CommitPosMap = FxHashMap::default();
    let mut commit_line_state: Vec<Option<&CommitHash>> = Vec::new();
    let mut line_last_occupied_pos_y: Vec<usize> = Vec::new();
    let mut first_parent_children = Vec::new();

    for (pos_y, commit) in commits.iter().enumerate() {
        if stopped(pos_y, cancel) {
            return None;
        }
        let is_primary = primary_spine.contains(&commit.commit_hash);
        first_parent_children.clear();
        first_parent_children.extend(links.children_hash(&commit.commit_hash).filter(
            |child_hash| links.parents_hash(child_hash).first() == Some(&commit.commit_hash),
        ));
        if first_parent_children.is_empty() {
            let merge_child_pos_y = links
                .children_hash(&commit.commit_hash)
                .map(|hash| commit_pos_map[hash].1)
                .min();

            // the tip of the primary branch takes column 0 when it is vacant and no merge line
            // above crosses it
            let col_0_vacant = commit_line_state.first().is_none_or(|c| c.is_none());
            let col_0_no_overlap = merge_child_pos_y.is_none_or(|child_y| {
                line_last_occupied_pos_y.first().copied().unwrap_or(0) <= child_y
            });
            let pos_x = if is_primary && col_0_vacant && col_0_no_overlap {
                0
            } else {
                get_first_vacant_line(
                    &commit_line_state,
                    &line_last_occupied_pos_y,
                    merge_child_pos_y,
                    min_col,
                )
            };
            add_commit_line(commit, &mut commit_line_state, pos_x);
            commit_pos_map.insert(&commit.commit_hash, (pos_x, pos_y));
            occupy_line(&mut line_last_occupied_pos_y, pos_x, pos_y);
        } else {
            let mut pos_x =
                update_commit_line(commit, &mut commit_line_state, &first_parent_children);

            // If this is a primary spine commit and update_commit_line placed it in a column > 0
            // (e.g. because first-parent children were on non-zero columns), properly relocate
            // the state line to column 0 if vacant to keep commit_line_state and commit_pos_map synchronized.
            if is_primary && pos_x != 0 && commit_line_state.first().is_none_or(|c| c.is_none()) {
                commit_line_state[pos_x] = None;
                commit_line_state[0] = Some(&commit.commit_hash);
                pos_x = 0;
            }

            commit_pos_map.insert(&commit.commit_hash, (pos_x, pos_y));
            for &child_hash in &first_parent_children {
                let child_pos_x = commit_pos_map[child_hash].0;
                occupy_line(&mut line_last_occupied_pos_y, child_pos_x, pos_y);
            }
        }
    }

    Some(commit_pos_map)
}

// Whether the layout stops at row `y`, looked at every few thousand rows, see `GraphLayout::calc`.
fn stopped(y: usize, cancel: &Cancel) -> bool {
    y.is_multiple_of(4096) && cancel.is_cancelled()
}

fn get_first_vacant_line(
    commit_line_state: &[Option<&CommitHash>],
    line_last_occupied_pos_y: &[usize],
    merge_child_pos_y: Option<usize>,
    min_col: usize,
) -> usize {
    commit_line_state
        .iter()
        .enumerate()
        .skip(min_col)
        .position(|(pos_x, commit)| {
            // A line can be vacant in the current state while still containing an edge above
            // this row. Reusing it for a merge edge that reaches above that edge would make two
            // unrelated branches appear to be connected.
            commit.is_none()
                && merge_child_pos_y.is_none_or(|merge_child_pos_y| {
                    line_last_occupied_pos_y.get(pos_x).copied().unwrap_or(0) <= merge_child_pos_y
                })
        })
        .map(|pos_x| pos_x + min_col)
        .unwrap_or_else(|| commit_line_state.len().max(min_col))
}

fn occupy_line(line_last_occupied_pos_y: &mut Vec<usize>, pos_x: usize, pos_y: usize) {
    if line_last_occupied_pos_y.len() <= pos_x {
        line_last_occupied_pos_y.resize(pos_x + 1, 0);
    }
    line_last_occupied_pos_y[pos_x] = pos_y;
}

fn add_commit_line<'a>(
    commit: &'a Commit,
    commit_line_state: &mut Vec<Option<&'a CommitHash>>,
    pos_x: usize,
) {
    if commit_line_state.len() <= pos_x {
        commit_line_state.resize(pos_x + 1, None);
    }
    commit_line_state[pos_x] = Some(&commit.commit_hash);
}

fn update_commit_line<'a>(
    commit: &'a Commit,
    commit_line_state: &mut [Option<&'a CommitHash>],
    target_commit_hashes: &[&CommitHash],
) -> usize {
    if commit_line_state.is_empty() {
        return 0;
    }
    let mut min_pos_x = commit_line_state.len().saturating_sub(1);
    for target_hash in target_commit_hashes {
        for (pos_x, commit_hash) in commit_line_state.iter().enumerate() {
            if let Some(hash) = commit_hash {
                if hash == target_hash {
                    commit_line_state[pos_x] = None;
                    if min_pos_x > pos_x {
                        min_pos_x = pos_x;
                    }
                    break;
                }
            }
        }
    }
    commit_line_state[min_pos_x] = Some(&commit.commit_hash);
    min_pos_x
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
    line_pos_x: usize,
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
    fn push_run(&mut self, rows: Range<usize>, pos_x: usize, line_pos_x: usize, parent: usize) {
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
            line_pos_x,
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
            .map(|run| Edge::new(EdgeType::Vertical, run.pos_x, run.line_pos_x));
        let mut edges: Vec<Edge> = self.rows[row].iter().copied().chain(runs).collect();
        edges.sort_by_key(|e| (e.associated_line_pos_x, e.pos_x, e.edge_type));
        edges.dedup();
        edges
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.rows.len()
    }
}

fn calc_edges(
    commit_pos_map: &CommitPosMap,
    commits: &[&Commit],
    links: &Links,
    min_col: usize,
    cancel: &Cancel,
) -> Option<(GraphEdges, usize)> {
    let mut max_pos_x = 0;
    let mut edges = GraphEdges::new(commits.len());

    // Draw first-parent lines before selecting columns for merge edges.
    for commit in commits {
        let (pos_x, pos_y) = commit_pos_map[&commit.commit_hash];
        if stopped(pos_y, cancel) {
            return None;
        }
        let hash = &commit.commit_hash;

        for child_hash in links.children_hash(hash) {
            let child_pos = commit_pos_map[child_hash];
            if commits[child_pos.1].parent_commit_hashes[0] == *hash {
                draw_connection(
                    &mut edges,
                    (pos_x, pos_y),
                    child_pos,
                    child_pos.0,
                    child_pos.0,
                );
            }
        }

        max_pos_x = max_pos_x.max(pos_x);

        // draw down edge if has parent but parent not in the graph (when max_count is set)
        if !commit.parent_commit_hashes.is_empty()
            && links
                .repository
                .commit(&commit.parent_commit_hashes[0])
                .is_none()
        {
            edges.push(pos_y, Edge::new(EdgeType::Down, pos_x, pos_x));
            edges.push_run(pos_y..commits.len(), pos_x, pos_x, pos_y);
        }
    }

    // the rows of each lane's commits, in order, to tell one between two rows in no time
    let mut lane_rows: Vec<Vec<usize>> = vec![Vec::new(); max_pos_x + 1];
    for (y, c) in commits.iter().enumerate() {
        lane_rows[commit_pos_map[&c.commit_hash].0].push(y);
    }
    let commit_in = |x: usize, rows: &Range<usize>| {
        lane_rows.get(x).is_some_and(|ys| {
            let first = ys.partition_point(|y| *y < rows.start);
            ys.get(first).is_some_and(|y| *y < rows.end)
        })
    };
    let mut occupied_columns = Vec::new();
    // Check every merge edge for overlaps, including edges whose endpoints share a column.
    for commit in commits {
        let (pos_x, pos_y) = commit_pos_map[&commit.commit_hash];
        if stopped(pos_y, cancel) {
            return None;
        }
        let hash = &commit.commit_hash;

        for child_hash in links.children_hash(hash) {
            let (child_pos_x, child_pos_y) = commit_pos_map[child_hash];
            if commits[child_pos_y].parent_commit_hashes[0] == *hash {
                continue;
            }

            let between = (child_pos_y + 1)..pos_y;
            // the lines of other commits over these rows, their ends included when they face
            // the rows between
            let other_lines = || {
                edges
                    .runs_crossing(child_pos_y..pos_y)
                    .filter(|run| run.parent != pos_y)
            };
            let in_the_way =
                commit_in(pos_x, &between) || other_lines().any(|run| run.pos_x == pos_x);
            let line_pos_x = if in_the_way {
                occupied_columns.clear();
                occupied_columns
                    .extend((0..max_pos_x + 2).map(|x| x < min_col || commit_in(x, &between)));
                for run in other_lines() {
                    occupied_columns[run.pos_x] = true;
                }
                // Prefer an existing column, then the shortest connection on either side.
                (0..occupied_columns.len())
                    .filter(|&x| !occupied_columns[x])
                    .min_by_key(|&x| {
                        (
                            x > max_pos_x,
                            x.abs_diff(pos_x) + x.abs_diff(child_pos_x),
                            x,
                        )
                    })
                    .expect("no commit or line is right of max_pos_x yet")
            } else {
                pos_x
            };

            draw_connection(
                &mut edges,
                (pos_x, pos_y),
                (child_pos_x, child_pos_y),
                line_pos_x,
                pos_x,
            );
            max_pos_x = max_pos_x.max(line_pos_x);
        }
    }

    Some((edges, max_pos_x))
}

// The line from the commit at `parent` up to its child at `child`, going vertically in column
// `line_x`, in the colour of the lane `color_x`.
fn draw_connection(
    edges: &mut GraphEdges,
    (parent_x, parent_y): (usize, usize),
    (child_x, child_y): (usize, usize),
    line_x: usize,
    color_x: usize,
) {
    for (y, x, straight, left_corner, right_corner) in [
        (
            parent_y,
            parent_x,
            EdgeType::Up,
            EdgeType::LeftBottom,
            EdgeType::RightBottom,
        ),
        (
            child_y,
            child_x,
            EdgeType::Down,
            EdgeType::LeftTop,
            EdgeType::RightTop,
        ),
    ] {
        if line_x == x {
            edges.push(y, Edge::new(straight, x, color_x));
            continue;
        }
        let (side, corner) = if line_x < x {
            (EdgeType::Left, left_corner)
        } else {
            (EdgeType::Right, right_corner)
        };
        edges.push(y, Edge::new(side, x, color_x));
        for x in (x.min(line_x) + 1)..x.max(line_x) {
            edges.push(y, Edge::new(EdgeType::Horizontal, x, color_x));
        }
        edges.push(y, Edge::new(corner, line_x, color_x));
    }
    edges.push_run(child_y..parent_y, line_x, color_x, parent_y);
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
