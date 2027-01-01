mod app;
mod background;
mod browse;
mod check;
mod color;
mod config;
mod context;
mod error;
mod event;
mod external;
mod git;
mod graph;
mod graph_commands;
mod kept_message;
mod keybind;
mod keys;
mod layout;
mod path_tree;
mod pointer;
mod protocol;
mod ref_commands;
mod refresher;
mod search;
mod usage;
mod view;
mod widget;

#[cfg(test)]
#[path = "tests/mailmap.rs"]
mod mailmap_tests;

#[cfg(test)]
mod test_support;

use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc};

use clap::Parser;
use ratatui::style::Stylize;

use crate::{
    app::{App, Ret},
    config::{GraphWidthType, ImageProtocolType, InitialSelection},
    error::Result,
};

/// Spoon - A lazygit-style git TUI with a rich commit graph
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Directory to open
    #[arg(short = 'C', long, value_name = "PATH", default_value = ".")]
    repo: PathBuf,

    /// Maximum number of commits to render
    #[arg(short = 'n', long, value_name = "NUMBER")]
    max_count: Option<std::num::NonZeroUsize>,

    /// Image protocol to render graph [default: auto]
    #[arg(short, long, value_name = "TYPE")]
    protocol: Option<ImageProtocolType>,

    /// Commit ordering algorithm [default: chrono]
    #[arg(short, long, value_name = "TYPE")]
    order: Option<git::SortCommit>,

    /// Commit graph image cell width [default: auto]
    #[arg(short, long, value_name = "TYPE")]
    graph_width: Option<GraphWidthType>,

    /// Commit graph image edge style [default: curved]
    #[arg(short = 's', long, value_name = "TYPE")]
    graph_style: Option<graph::GraphStyle>,

    /// Enable antialiasing for commit graph images [default: enabled]
    #[arg(long, conflicts_with = "no_graph_antialias")]
    graph_antialias: bool,

    /// Disable antialiasing for commit graph images
    #[arg(long, conflicts_with = "graph_antialias")]
    no_graph_antialias: bool,

    /// Initial selection of commit [default: latest]
    #[arg(short, long, value_name = "TYPE")]
    initial_selection: Option<InitialSelection>,

    /// Primary branch to keep on the leftmost column
    #[arg(short = 'b', long, value_name = "BRANCH")]
    primary_branch: Option<String>,

    /// Start on the local changes page
    #[arg(long)]
    local_changes: bool,
}

impl Args {
    fn resolve_graph_antialias(&self, configured: Option<bool>) -> bool {
        if self.graph_antialias {
            true
        } else if self.no_graph_antialias {
            false
        } else {
            configured.unwrap_or(true)
        }
    }
}

impl From<Option<ImageProtocolType>> for protocol::ImageProtocol {
    fn from(protocol: Option<ImageProtocolType>) -> Self {
        match protocol {
            Some(ImageProtocolType::Auto) | None => protocol::auto_detect(),
            Some(ImageProtocolType::Iterm) => protocol::ImageProtocol::Iterm2,
            Some(ImageProtocolType::Kitty) => protocol::ImageProtocol::Kitty,
            Some(ImageProtocolType::KittyUnicode) => {
                protocol::ImageProtocol::KittyUnicode(protocol::Escapes::detect())
            }
        }
    }
}

// How often the branches, HEAD and the operation in progress are checked for changes made outside
// the app: each check runs 3-4 git processes, so shorter costs CPU, longer leaves another terminal's checkout unseen.
const REFS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
// How often the local changes are checked: git status walks the whole working tree, which is
// slow in big repositories; focusing the terminal checks right away, see `refresh_now`.
const FILES_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

// How many of the newest commits the app starts with, the others loading while it shows them: more
// than a screen or two shows, and as quick to load as fewer.
const NEWEST_COMMITS: usize = 1000;

// How long the newest commits load before the others start loading beside them: a small repository
// is loaded by then, and never loads twice.
const WHOLE_LOAD_AFTER: std::time::Duration = std::time::Duration::from_millis(100);

// The error in words, like toml's naming the line of the config, not as Rust's `Debug` shows it.
fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args = Args::parse();
    let (core_config, ui_config, graph_config, color_theme, keybind_patch) = config::load()?;
    let keybind = keybind::KeyBind::new(keybind_patch);

    let max_count = args.max_count.map(std::num::NonZeroUsize::get);
    let image_protocol = args.protocol.or(core_config.option.protocol).into();
    let order = args.order.or(core_config.option.order).unwrap_or_default();
    let graph_width = args.graph_width.or(core_config.option.graph_width);
    let graph_style = args
        .graph_style
        .or(core_config.option.graph_style)
        .unwrap_or_default();
    let graph_antialias = args.resolve_graph_antialias(core_config.option.graph_antialias);
    let graph_image_width_mode = graph_config.row_image_width;
    let initial_selection = args
        .initial_selection
        .or(core_config.option.initial_selection)
        .unwrap_or(InitialSelection::Latest);
    let primary_branch = args.primary_branch.filter(|s| !s.is_empty());
    let launch = app::Launch {
        page: if args.local_changes {
            app::StartPage::LocalChanges
        } else {
            app::StartPage::Graph
        },
        selection: initial_selection,
        fetch: true,
    };

    let loader = Loader {
        options: git::LoadOptions {
            path: args.repo,
            sort: order,
            max_count,
            primary_branch,
        },
        graph_width,
        launch,
        newest: NEWEST_COMMITS,
    };

    let search_options = Rc::new(std::cell::Cell::new(core_config.search));
    let ctx = Rc::new(context::AppContext {
        keybind,
        core_config,
        ui_config,
        color_theme,
        image_protocol,
        graph: RefCell::new(context::GraphRender {
            color_set: color::GraphColorSet::new(&graph_config.color),
            style: graph_style,
            antialias: graph_antialias,
            image_width_mode: graph_image_width_mode,
            cell_width_type: graph::CellWidthType::Double,
            cell_pixels: protocol::cell_pixels,
        }),
        running_tasks: Default::default(),
        key_names: Default::default(),
        layout: Default::default(),
        wrap: Default::default(),
        diff_layout: Default::default(),
        diff_options: Default::default(),
        usage: RefCell::new(usage::Usage::read(config::state_dir().as_deref())),
        state_dir: config::state_dir(),
        search_options,
        pasting: Default::default(),
        now: std::time::Instant::now,
    });

    let mut terminal = ratatui::init();
    // a panic is a bug, which stops the app: ratatui's hook gives the terminal back and prints it;
    // on another thread the main one would go on, so the app exits there, before `TerminalGuard`
    // is dropped. Set before the threads start, the input's first.
    let crash = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        crash(info);
        if std::thread::current().name() != Some("main") {
            std::process::exit(101);
        }
    }));
    let ec = event::EventController::init();
    // gives the terminal back however this ends, an error loading the repository included
    let terminal_guard = TerminalGuard;
    // the focus coming back reloads what changed meanwhile, like lazygit; the mouse drags the
    // borders of the panels
    let _ = ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::EnableFocusChange,
        ratatui::crossterm::event::EnableMouseCapture,
        ratatui::crossterm::event::EnableBracketedPaste
    );
    let Some((repository, layout, whole)) = loader.load_showing(&ctx, &ec, &mut terminal)? else {
        return Ok(());
    };
    // loaded again in the background by the app, which hands it over, see `Ret::Reload`
    let mut repository = Arc::new(repository);
    ec.set_refresher(refresher::spawn(
        ec.sender(),
        repository.path().to_path_buf(),
        repository.git_files().clone(),
        REFS_INTERVAL,
        FILES_INTERVAL,
    ));
    let mut restart = Restart {
        before: app::Before::Start(whole),
        layout,
        images: None,
        cells: CellWidth::Fit,
    };

    // of the message typed, as the app quits, said once the terminal is given back
    let mut kept = Ok(());
    let ret = loop {
        let size = ratatui::crossterm::terminal::size()?;
        let ran = loader.with_app(&repository, size, &ctx, &ec, restart, |mut app| {
            app.run(&mut terminal).map(|ret| match ret {
                Ret::Quit => {
                    kept = app.keep_state();
                    None
                }
                Ret::Reload {
                    context,
                    repository,
                    layout,
                    images,
                } => Some((app.into_shell(), context, layout, Some(repository), images)),
                Ret::Regraph {
                    context,
                    layout,
                    images,
                } => Some((app.into_shell(), context, layout, None, images)),
            })
        });
        match ran {
            Ok(Ok(None)) => break Ok(()),
            Ok(Ok(Some((shell, context, layout, reloaded, images)))) => {
                restart = Restart {
                    before: app::Before::App(Box::new(shell), context),
                    layout: *layout,
                    images,
                    cells: CellWidth::after(&repository),
                };
                if let Some(reloaded) = reloaded {
                    let before = std::mem::replace(&mut repository, Arc::new(*reloaded));
                    background::drop_elsewhere(before);
                }
            }
            Ok(Err(e)) => break Err(e.into()),
            Err(e) => break Err(e),
        }
    };

    drop(terminal_guard);
    ret.and(kept.map_err(Into::into))
}

// How the app is made: at the start or as it was before, with the graph laid out on the thread loading the repository or folding a merge.
struct Restart {
    before: app::Before,
    layout: graph::GraphLayout,
    // the graph images of the app before, see `Ret::Regraph`
    images: Option<graph::GraphImages>,
    cells: CellWidth,
}

// How wide the cells of the graph are, see `check::decide_cell_width_type`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CellWidth {
    // as fits the terminal
    Fit,
    // as they were before
    Keep,
}

impl CellWidth {
    // Those of the app made again after showing `before`: picked at the start and kept, so the graph
    // is cut like on a resize; picked again after the newest commits only, the others may make the
    // graph wider.
    fn after(before: &git::Repository) -> Self {
        match before.is_newest_only() {
            true => CellWidth::Fit,
            false => CellWidth::Keep,
        }
    }
}

// What the repository and its graph are loaded with, the same on each reload; the tests load
// with it too, see `tests/app.rs`.
struct Loader {
    options: git::LoadOptions,
    // the rest of how the graph is drawn is in `AppContext::graph`
    graph_width: Option<GraphWidthType>,
    launch: app::Launch,
    // how many of the newest commits the app starts with, see `NEWEST_COMMITS`
    newest: usize,
}

impl Loader {
    // Loads the repository the app starts with, its newest commits, and lays its graph out, as work
    // to run on another thread; all of them load beside it, see `load_whole`.
    fn load_work(
        &self,
    ) -> impl FnOnce() -> std::result::Result<(git::Repository, graph::GraphLayout), String> + Send
    {
        let options = self.options.clone();
        let newest = self.newest;
        move || {
            let cancel = Default::default();
            let repository = options.load_newest(newest, &cancel)?;
            let primary_branch = options.primary_branch.as_deref();
            let layout =
                graph::GraphLayout::calc(&repository, primary_branch, &Default::default(), &cancel)
                    .expect("laid out, never cancelled");
            Ok((repository, layout))
        }
    }

    // Loads all the commits in the background, for the app to show once there; None when the newest
    // are all there is to load.
    fn load_whole(&self, ec: &event::EventController) -> Option<app::WholeLoad> {
        let more = self.options.max_count.is_none_or(|max| max > self.newest);
        more.then(|| app::WholeLoad::start(self.options.clone(), ec.sender()))
    }

    // `load_work` on another thread, saying so on the screen once it takes long (see
    // `shows_loading`), blank before, with the whole history still loading when that shows the
    // newest commits only; None when quit before.
    fn load_showing(
        &self,
        ctx: &context::AppContext,
        ec: &event::EventController,
        terminal: &mut ratatui::DefaultTerminal,
    ) -> Result<Option<(git::Repository, graph::GraphLayout, Option<app::WholeLoad>)>> {
        // dropped only by quitting, which ends the work with the app
        let work = self.load_work();
        let job = background::Job::read(ec.sender(), move |_| work());
        let path = std::fs::canonicalize(&self.options.path).unwrap_or(self.options.path.clone());
        let message = format!("Loading {}…", path.display());
        let whole_due = job.started() + WHOLE_LOAD_AFTER;
        let mut whole = None;
        // the whole history loaded first, for the app to land
        let mut landed = None;
        loop {
            if let Some(loaded) = job.try_take() {
                let (repository, layout) = loaded?;
                if repository.is_newest_only() {
                    whole = whole.or_else(|| self.load_whole(ec));
                    landed.into_iter().for_each(|event| ec.send(event));
                } else if let Some(whole) = whole.take() {
                    whole.stop();
                }
                return Ok(Some((repository, layout, whole)));
            }
            let drawn = std::time::Instant::now();
            if whole.is_none() && drawn >= whole_due {
                whole = self.load_whole(ec);
            }
            terminal.draw(|f| {
                if !background::shows_loading(job.started()) {
                    return;
                }
                let line = ratatui::text::Line::raw(message.as_str()).fg(ctx.color_theme.muted_fg);
                let area = f.area();
                let row =
                    ratatui::layout::Rect::new(area.x, area.y + area.height / 2, area.width, 1);
                f.render_widget(ratatui::widgets::Paragraph::new(line).centered(), row);
            })?;
            // woken up to say it is loading once it takes long
            let due = (whole.is_none() && drawn < whole_due).then_some(whole_due);
            let event = match background::next_shown(drawn).into_iter().chain(due).min() {
                Some(at) => {
                    ec.recv_timeout(at.saturating_duration_since(std::time::Instant::now()))
                }
                None => Some(ec.recv()),
            };
            match event {
                Some(event::AppEvent::Key(key)) => {
                    let quits = matches!(
                        ctx.keybind.event_in(keybind::Scope::Global, &key),
                        Some(keybind::UserEvent::Quit | keybind::UserEvent::ForceQuit)
                    );
                    if quits {
                        return Ok(None);
                    }
                }
                Some(event @ event::AppEvent::Reloaded { .. }) => landed = Some(event),
                _ => {}
            }
        }
    }

    // Runs `run` on the app of `repository`, its graph's cells as wide as a terminal of `size`
    // (columns, rows) fits when it starts, as it was before when made again (`restart`).
    fn with_app<R>(
        &self,
        repository: &Arc<git::Repository>,
        size: (u16, u16),
        ctx: &Rc<context::AppContext>,
        ec: &event::EventController,
        restart: Restart,
        run: impl FnOnce(App) -> R,
    ) -> Result<R> {
        let Restart {
            before,
            layout,
            images,
            cells,
        } = restart;
        // laid out on the thread loading it; a merge folded or unfolded meanwhile is laid out
        // again there, see `App::regraph_if_stale`
        let graph = graph::Graph::of(repository, layout);
        let cell_width_type = match cells {
            CellWidth::Fit => {
                // the commits panel, inside its borders, beside the sidebar
                let page = size
                    .0
                    .saturating_sub(app::sidebar_width(ctx, size.0))
                    .saturating_sub(2);
                check::decide_cell_width_type(&graph, page, self.graph_width)
            }
            CellWidth::Keep => ctx.graph.borrow().cell_width_type,
        };
        ctx.graph.borrow_mut().cell_width_type = cell_width_type;
        let graph_image_manager = ctx.graph_image_manager(graph);
        let graph_image_manager = match images {
            Some(images) => graph_image_manager.with_images(images),
            None => graph_image_manager,
        };
        let app = App::new(
            repository,
            self.options.clone(),
            graph_image_manager,
            self.launch,
            ctx.clone(),
            ec,
            before,
        );
        Ok(run(app))
    }
}

// Gives the terminal back however the app ends: quitting, an error while reloading, or a panic
// on the main thread.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

// Turns off what the app turned on in the terminal: ratatui's own restoring leaves the mouse
// captured.
fn restore_terminal() {
    let _ = ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::DisableFocusChange,
        ratatui::crossterm::event::DisableMouseCapture,
        ratatui::crossterm::event::DisableBracketedPaste
    );
    ratatui::restore();
}
