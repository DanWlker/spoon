// What every page draws and handles keys with: the config, the theme, the keys, and the state
// shared across pages and refreshes.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

use rustc_hash::FxHashMap;

use crate::{
    color::ColorTheme,
    color::GraphColorSet,
    config::{CoreConfig, GraphColorConfig, UiConfig},
    git::{DiffOptions, RunningTasks},
    graph::{CellWidthType, Graph, GraphImageManager, GraphImageWidthMode, GraphStyle},
    keybind::{KeyBind, Scope, UserEvent},
    layout::PanelLayout,
    protocol::ImageProtocol,
    search::SearchOptions,
    usage::Usage,
    widget::diff::DiffLayout,
};

#[derive(Debug)]
pub struct AppContext {
    pub keybind: KeyBind,
    pub core_config: CoreConfig,
    pub ui_config: UiConfig,
    pub color_theme: ColorTheme,
    pub image_protocol: ImageProtocol,
    // the graph images are drawn with, shared by the main graph and the submodule graphs the
    // pages build beside it, see `graph_image_manager`
    pub graph: RefCell<GraphRender>,
    // the git commands running in the background, kept across refreshes
    pub running_tasks: RefCell<RunningTasks>,
    // the keys of the hints in the status bar, see `short_keys`
    pub key_names: RefCell<FxHashMap<(Scope, Vec<UserEvent>), String>>,
    // the sizes of the panels, set by the user, kept across refreshes
    pub layout: RefCell<PanelLayout>,
    // long lines of the diffs and file previews wrapped, see `UserEvent::ToggleWrap`
    pub wrap: Cell<bool>,
    // the diffs shown in one column or side by side, see `ParsedDiff::split_rows`
    pub diff_layout: Cell<DiffLayout>,
    // the lines around each change and the whitespace the diffs show, see `UserEvent::ToggleWhitespace`
    pub diff_options: Cell<DiffOptions>,
    // how often each action ran, for the keys list
    pub usage: RefCell<Usage>,
    // where the message typed and `usage` are kept over quitting, none in the tests, see
    // `kept_message`
    pub state_dir: Option<PathBuf>,
    // the options of every search, toggled while typing any of them, shared with the commit list
    pub search_options: Rc<Cell<SearchOptions>>,
    // typing the keys of a paste but its last, which a search applies once, see `App::paste`
    pub pasting: Cell<bool>,
    // the time double clicks and the popup waiting for a second press go by: the system's, and
    // in the tests one that moves only when they say, see `test_support::clock`
    pub now: fn() -> std::time::Instant,
}

// What a commit graph image is drawn with. The color set, style and antialias come from the
// config; the cell width is decided once for the main graph and reused by the submodule graphs.
#[derive(Debug, Clone)]
pub struct GraphRender {
    pub color_set: GraphColorSet,
    pub style: GraphStyle,
    pub antialias: bool,
    pub image_width_mode: GraphImageWidthMode,
    pub cell_width_type: CellWidthType,
    // the size of a cell in pixels as the terminal tells it, read each time a graph is drawn
    // anew, so a font changed meanwhile is followed; none in the tests, which run in any terminal
    pub cell_pixels: fn() -> Option<(u16, u16)>,
}

impl Default for GraphRender {
    fn default() -> Self {
        Self {
            color_set: GraphColorSet::new(&GraphColorConfig::default()),
            style: GraphStyle::Rounded,
            // off, as the app's default, see `Args::resolve_graph_antialias`
            antialias: false,
            image_width_mode: GraphImageWidthMode::Compact,
            cell_width_type: CellWidthType::Double,
            cell_pixels: || None,
        }
    }
}

impl AppContext {
    // Shows every diff side by side, or in one column.
    pub fn toggle_diff_layout(&self) {
        self.diff_layout.set(self.diff_layout.get().toggled());
    }

    // Shows a line more or fewer around the changes of every diff, by `event`, at least one: git
    // applies no hunk staged without any. Returns whether it changed.
    pub fn adjust_diff_context(&self, event: UserEvent) -> bool {
        let mut options = self.diff_options.get();
        let context = options.context;
        options.context = match event {
            UserEvent::IncreaseDiffContext => context.saturating_add(1),
            _ => context.saturating_sub(1).max(1),
        };
        self.diff_options.set(options);
        options.context != context
    }

    // Leaves the changes of whitespace only out of every diff and blame, or shows them again: what
    // is shown is to be loaded again, see `UserEvent::ToggleWhitespace` in `App`.
    pub fn toggle_whitespace(&self) {
        let mut options = self.diff_options.get();
        options.whitespace = options.whitespace.toggled();
        self.diff_options.set(options);
    }

    // The image manager of a graph built beside the main one, drawn with the same settings.
    pub fn graph_image_manager<'a>(&self, graph: Graph<'a>) -> GraphImageManager<'a> {
        let render = self.graph.borrow();
        let image_params = crate::graph::ImageParams::new(
            &render.color_set,
            render.cell_width_type,
            render.antialias,
        )
        .fit_cell((render.cell_pixels)());
        GraphImageManager::new(
            graph,
            image_params,
            render.cell_width_type,
            render.style,
            render.image_width_mode,
            self.image_protocol,
        )
    }

    // The keys of the events for a hint, see `KeyBind::short_keys`, found once for each.
    pub fn short_keys(&self, scope: Scope, events: &[UserEvent]) -> String {
        let mut names = self.key_names.borrow_mut();
        names
            .entry((scope, events.to_vec()))
            .or_insert_with(|| self.keybind.short_keys(scope, events))
            .clone()
    }
}
