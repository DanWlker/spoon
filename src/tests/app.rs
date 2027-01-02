// Tests of the whole app, run as `main` runs it but without a terminal: the keys and the changes
// made to the repository meanwhile are the steps of a script, see `Harness::run`.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    layout::Rect,
};

use super::{
    App, AppContext, AppEvent, Before, GraphFilter, InitialSelection, Kept, Launch, PendingClear,
    Press, Ret, StartPage, StatusLine,
};
use crate::{
    background::Loads,
    event::EventController,
    git::{refs_snapshot, CommitHash, FilesSnapshot, LoadOptions, NamedRef, SortCommit},
    graph::{CellWidthType, GraphLayout},
    keybind::{parse_key_event, KeyHint, Scope, UserEvent},
    layout::{Panel, ZoomPanel},
    search::SearchOutcome,
    test_support::{git::git, ui::test_ctx},
    view::{DetailFocus, View},
    widget::commit_tabs::DetailTab,
    widget::diff::DiffLayout,
    widget::file_tree::TreeView,
    widget::git_dialog::GitDialog,
    widget::ref_list::RefSelection,
    widget::style::LEFT_CAP,
    widget::style::RIGHT_CAP,
    widget::style::WHEEL_ROWS,
    CellWidth, Loader, Restart, NEWEST_COMMITS,
};

// The terminal the app is laid out in, (columns, rows).
const SIZE: (u16, u16) = (160, 40);
// The longest a git command run in the background, or a condition waited for, may take.
const TIMEOUT: Duration = Duration::from_secs(30);

enum Step {
    // a key, named as in the keybind config: "j", "shift-d", "esc", "ctrl-c"
    Key(KeyEvent),
    // keys pressed one right after another, before what the first does is done
    KeysAtOnce(Vec<KeyEvent>),
    // an event the app sends itself, like running a command in the terminal
    Event(Box<AppEvent>),
    // something done outside the app, like in another terminal
    Outside(Box<dyn FnOnce(&Path)>),
    // the refs and the local changes checked, as the refresher does every few seconds
    Tick,
    // the refs only checked, as the refresher does more often than the local changes
    RefsTick,
    // waits until the repository is so, like once a fetch in the background is done
    WaitFor(Box<dyn Fn(&Path) -> bool>),
    // time passing without a key, for what the app shows after a while
    Sleep(Duration),
    // a frame drawn, placing the borders that ctrl and the arrow keys move, then its text checked
    Draw(Box<dyn FnOnce(&str)>),
    Check(Box<dyn FnOnce(&App)>),
    // acts on the app right away, before what it starts in the background is done
    Act(Act),
    // a frame drawn, and the cell of the text in it (moved by the offset) kept for `Mouse`
    Locate(&'static str, (i32, i32)),
    // the mouse at the cell located last, in the frame drawn then
    Mouse(TestGesture),
    // steps whose events come together, handled before the app draws again
    Together(Vec<Step>),
}

// What the mouse does in a test, at the cell located last, see `mouse_on`.
#[derive(Debug, Clone, Copy)]
enum TestGesture {
    Click,
    CtrlClick,
    RightClick,
    // pressed there, dragged through the cells of these texts in the same frame, released
    Drag(&'static [&'static str]),
    // pressed there, dragged by so many cells, released
    DragBy(i32, i32),
    WheelDown,
    WheelUp,
    Hover,
}

// Something done to the app right away.
type Act = Box<dyn FnOnce(&mut App)>;

// A frame drawn, cell by cell.
type Cells = Vec<Vec<String>>;

thread_local! {
    // the frame drawn by the last `Step::Locate`, and the cell it located
    static LOCATED: RefCell<(Cells, (u16, u16))> = RefCell::default();
}

// `gesture` on the first `text` drawn, standing alone (not inside a word or a hash).
fn mouse_on(text: &'static str, gesture: TestGesture) -> Vec<Step> {
    mouse_at(text, (0, 0), gesture)
}

// `gesture` on the cell `offset` from the first `text` drawn.
fn mouse_at(text: &'static str, offset: (i32, i32), gesture: TestGesture) -> Vec<Step> {
    vec![Step::Locate(text, offset), Step::Mouse(gesture)]
}

// A double click on `text`: a click, the frame drawn again as between two real clicks, a click on
// the same cell, whatever it shows then.
fn double_click(text: &'static str) -> Vec<Step> {
    let mut steps = mouse_on(text, TestGesture::Click);
    steps.extend(draw());
    steps.push(Step::Mouse(TestGesture::Click));
    steps
}

// The cell where `text` is drawn first in `cells`, standing alone.
fn find_cell(cells: &[Vec<String>], text: &str) -> (u16, u16) {
    let chars: Vec<String> = text.chars().map(String::from).collect();
    let alone = |cell: Option<&String>| {
        cell.is_none_or(|c| !c.chars().all(|c| c.is_alphanumeric()) || c.is_empty())
    };
    for (y, row) in cells.iter().enumerate() {
        for x in 0..row.len().saturating_sub(chars.len() - 1) {
            let at = row[x..x + chars.len()] == chars[..];
            let before = x.checked_sub(1).and_then(|b| row.get(b));
            if at && alone(before) && alone(row.get(x + chars.len())) {
                return (x as u16, y as u16);
            }
        }
    }
    let screen: Vec<String> = cells.iter().map(|row| row.concat()).collect();
    panic!("{text:?} not drawn in\n{}", screen.join("\n"));
}

fn mouse_event(kind: MouseEventKind, (x, y): (u16, u16), modifiers: KeyModifiers) -> AppEvent {
    AppEvent::Mouse(MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers,
    })
}

// The keys of `keys`, separated by spaces.
fn keys(keys: &str) -> Vec<Step> {
    keys.split(' ')
        .map(|key| Step::Key(parse_key_event(key).unwrap()))
        .collect()
}

fn keys_at_once(keys: &str) -> Vec<Step> {
    let keys = keys.split(' ').map(|key| parse_key_event(key).unwrap());
    vec![Step::KeysAtOnce(keys.collect())]
}

// The keys typing `text`.
fn typing(text: &str) -> Vec<Step> {
    text.chars()
        .map(|c| Step::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
        .collect()
}

fn outside(f: impl FnOnce(&Path) + 'static) -> Vec<Step> {
    vec![Step::Outside(Box::new(f))]
}

// A git command run outside the app.
fn outside_git(args: &'static [&'static str]) -> Vec<Step> {
    outside(move |path| {
        git(path, args);
    })
}

fn wait_for(f: impl Fn(&Path) -> bool + 'static) -> Vec<Step> {
    vec![Step::WaitFor(Box::new(f))]
}

fn check(f: impl FnOnce(&App) + 'static) -> Vec<Step> {
    vec![Step::Check(Box::new(f))]
}

fn draw() -> Vec<Step> {
    screen(|_| {})
}

// A frame drawn, its rows one per line.
fn screen(f: impl FnOnce(&str) + 'static) -> Vec<Step> {
    vec![Step::Draw(Box::new(f))]
}

fn sleep(millis: u64) -> Vec<Step> {
    vec![Step::Sleep(Duration::from_millis(millis))]
}

fn tick() -> Vec<Step> {
    vec![Step::Tick]
}

struct Harness {
    path: PathBuf,
    loader: Loader,
    ctx: Rc<AppContext>,
    ec: EventController,
    // how many times the repository was loaded, the first time and those failing included
    loads: std::cell::Cell<usize>,
    // how many times the graph was laid out again after folding a merge, those dropped included
    regraphs: std::cell::Cell<usize>,
    // done to the app as it starts, before the commits older than its first ones land
    at_start: Option<Act>,
    quit: bool,
}

impl Harness {
    fn new(path: &Path, launch: Launch) -> Self {
        let loader = Loader {
            options: LoadOptions {
                path: path.to_path_buf(),
                sort: SortCommit::Chronological,
                max_count: None,
                primary_branch: None,
            },
            graph_width: None,
            launch,
            newest: NEWEST_COMMITS,
        };
        Harness {
            path: path.to_path_buf(),
            loader,
            ctx: test_ctx(),
            ec: EventController::without_terminal(),
            loads: Default::default(),
            regraphs: Default::default(),
            at_start: None,
            quit: false,
        }
    }

    // Starts the app and runs the steps on it, one after another; after each, the events it sent,
    // the git command it runs in the background and the reloads are handled, as the app would
    // before the next key.
    fn run(&mut self, steps: Vec<Vec<Step>>) {
        let mut steps = steps.into_iter().flatten();
        let (path, ctx, ec, quit) = (&self.path, &self.ctx, &self.ec, &mut self.quit);
        let (loads, regraphs) = (&self.loads, &self.regraphs);
        let at_start = &mut self.at_start;
        let (repository, layout) = self.loader.load_work()().unwrap();
        // loading beside it, as in `Loader::load_showing`
        let whole = repository
            .is_newest_only()
            .then(|| self.loader.load_whole(ec))
            .flatten();
        let mut repository = Arc::new(repository);
        loads.set(loads.get() + 1);
        let mut restart = Restart {
            before: Before::Start(whole),
            layout,
            images: None,
            cells: CellWidth::Fit,
        };
        loop {
            // what the app was before reloading, None once done
            let next = self
                .loader
                .with_app(&repository, SIZE, ctx, ec, restart, |mut app| loop {
                    if let Some(act) = at_start.take() {
                        app.prepare_render(Rect::new(0, 0, SIZE.0, SIZE.1));
                        act(&mut app);
                    }
                    if let Some(ret) = settle(&mut app, ec, ctx, loads, regraphs) {
                        return match ret {
                            Ret::Quit => {
                                app.keep_state().unwrap();
                                *quit = true;
                                None
                            }
                            Ret::Reload {
                                context,
                                repository,
                                layout,
                                images,
                            } => {
                                Some((app.into_shell(), context, layout, Some(repository), images))
                            }
                            Ret::Regraph {
                                context,
                                layout,
                                images,
                            } => Some((app.into_shell(), context, layout, None, images)),
                        };
                    }
                    take_step(steps.next()?, &mut app, path, ec);
                })
                .unwrap();
            match next {
                None => return,
                Some((shell, context, layout, reloaded, images)) => {
                    restart = Restart {
                        before: Before::App(Box::new(shell), context),
                        layout: *layout,
                        images,
                        cells: CellWidth::after(&repository),
                    };
                    if let Some(reloaded) = reloaded {
                        repository = Arc::new(*reloaded);
                    }
                }
            }
        }
    }
}

// Handles the events sent meanwhile, waiting for the git command and the reload running in the
// background; returns what ends or reloads the app.
fn settle(
    app: &mut App,
    ec: &EventController,
    ctx: &AppContext,
    loads: &std::cell::Cell<usize>,
    regraphs: &std::cell::Cell<usize>,
) -> Option<Ret> {
    // a frame drawn after the events handled, as the app draws after each batch of them
    let mut handled = false;
    loop {
        let now = (ctx.now)();
        app.expire(now);
        app.prepare_render(Rect::new(0, 0, SIZE.0, SIZE.1));
        let running = !ctx.running_tasks.borrow().is_empty();
        let busy = running || app.is_reloading() || app.is_loading();
        let event = if busy {
            // until what the app wakes up for, like the search once typing settled
            let wake = app.next_wake(now);
            let wait = wake.map_or(TIMEOUT, |at| at.saturating_duration_since(now));
            match ec.recv_timeout(wait.min(TIMEOUT)) {
                Some(event) => event,
                None if wake.is_some() => continue,
                None => panic!("the git command, the reload or the diff loading to finish"),
            }
        } else {
            match ec.try_recv() {
                Some(event) => event,
                None if handled => {
                    handled = false;
                    render(app);
                    continue;
                }
                None => return None,
            }
        };
        handled = true;
        match event {
            AppEvent::Reloaded { .. } => loads.set(loads.get() + 1),
            AppEvent::Regraphed { .. } => regraphs.set(regraphs.get() + 1),
            _ => {}
        }
        if let Some(ret) = app.handle_event(event) {
            return Some(ret);
        }
    }
}

// A frame of the app as it is, its text.
fn render(app: &mut App) -> Vec<Vec<String>> {
    let backend = ratatui::backend::TestBackend::new(SIZE.0, SIZE.1);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let keys = app.keys_popup_keys();
    let frame = terminal.draw(|f| app.render(f, &keys)).unwrap();
    frame
        .buffer
        .content
        .chunks(SIZE.0 as usize)
        .map(|row| row.iter().map(|c| c.symbol().to_string()).collect())
        .collect()
}

fn take_step(step: Step, app: &mut App, path: &Path, ec: &EventController) {
    match step {
        Step::Together(steps) => steps
            .into_iter()
            .for_each(|step| take_step(step, app, path, ec)),
        Step::Key(key) => ec.send(AppEvent::Key(key)),
        Step::KeysAtOnce(keys) => keys.into_iter().for_each(|key| ec.send(AppEvent::Key(key))),
        Step::Event(event) => ec.send(*event),
        Step::Outside(f) => f(path),
        Step::RefsTick => {
            let git_dir = app.repository.git_files();
            ec.send(AppEvent::RefsSnapshot(
                refs_snapshot(path, git_dir).unwrap(),
                Default::default(),
            ));
        }
        Step::Tick => {
            let git_dir = app.repository.git_files();
            ec.send(AppEvent::RefsSnapshot(
                refs_snapshot(path, git_dir).unwrap(),
                Default::default(),
            ));
            ec.send(AppEvent::FilesTick(
                FilesSnapshot::load(path, git_dir).unwrap(),
                Default::default(),
            ));
        }
        Step::WaitFor(f) => {
            let started = Instant::now();
            while !f(path) {
                assert!(started.elapsed() < TIMEOUT, "waited too long");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        // the app's time, see `test_support::clock`
        Step::Sleep(duration) => crate::test_support::clock::advance(duration),
        Step::Draw(f) => {
            let backend = ratatui::backend::TestBackend::new(SIZE.0, SIZE.1);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let keys = app.keys_popup_keys();
            let frame = terminal.draw(|f| app.render(f, &keys)).unwrap();
            let rows = frame.buffer.content.chunks(SIZE.0 as usize);
            let text: Vec<String> = rows
                .map(|r| r.iter().map(|c| c.symbol()).collect())
                .collect();
            f(&text.join("\n"));
        }
        Step::Check(f) => f(app),
        Step::Act(f) => f(app),
        Step::Locate(text, (dx, dy)) => {
            let backend = ratatui::backend::TestBackend::new(SIZE.0, SIZE.1);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let keys = app.keys_popup_keys();
            let frame = terminal.draw(|f| app.render(f, &keys)).unwrap();
            let cells: Vec<Vec<String>> = frame
                .buffer
                .content
                .chunks(SIZE.0 as usize)
                .map(|row| row.iter().map(|c| c.symbol().to_string()).collect())
                .collect();
            let (x, y) = find_cell(&cells, text);
            let at = ((x as i32 + dx) as u16, (y as i32 + dy) as u16);
            LOCATED.with(|located| *located.borrow_mut() = (cells, at));
        }
        Step::Mouse(gesture) => {
            let (cells, at) = LOCATED.with(|located| located.borrow().clone());
            let none = KeyModifiers::NONE;
            let left = MouseButton::Left;
            let press = |at, modifiers| {
                ec.send(mouse_event(MouseEventKind::Down(left), at, modifiers));
                ec.send(mouse_event(MouseEventKind::Up(left), at, modifiers));
            };
            let drag = |through: Vec<(u16, u16)>| {
                ec.send(mouse_event(MouseEventKind::Down(left), at, none));
                for cell in &through {
                    ec.send(mouse_event(MouseEventKind::Drag(left), *cell, none));
                }
                let end = through.last().copied().unwrap_or(at);
                ec.send(mouse_event(MouseEventKind::Up(left), end, none));
            };
            match gesture {
                TestGesture::Click => press(at, none),
                TestGesture::CtrlClick => press(at, KeyModifiers::CONTROL),
                TestGesture::RightClick => ec.send(mouse_event(
                    MouseEventKind::Down(MouseButton::Right),
                    at,
                    none,
                )),
                TestGesture::Drag(texts) => {
                    drag(texts.iter().map(|text| find_cell(&cells, text)).collect())
                }
                TestGesture::DragBy(dx, dy) => {
                    // off the screen's edge, at it
                    let by = |at: u16, d: i32| (at as i32 + d).max(0) as u16;
                    drag(vec![(by(at.0, dx), by(at.1, dy))])
                }
                TestGesture::WheelDown => {
                    ec.send(mouse_event(MouseEventKind::ScrollDown, at, none))
                }
                TestGesture::WheelUp => ec.send(mouse_event(MouseEventKind::ScrollUp, at, none)),
                TestGesture::Hover => ec.send(mouse_event(MouseEventKind::Moved, at, none)),
            }
        }
    }
}

fn launch() -> Launch {
    Launch {
        page: StartPage::Graph,
        selection: InitialSelection::Latest,
        fetch: false,
    }
}

// A repository at `dir/work`: f.txt changed on master after the branch feat, which changes it too.
// The commits a minute apart, so the graph shows them in the same order however fast they are made:
// c2, feat1, c1.
fn repository(dir: &Path) -> PathBuf {
    let path = dir.join("work");
    std::fs::create_dir(&path).unwrap();
    let run = |args: &[&str]| {
        git(&path, args);
    };
    run(&["init", "-q", "-b", "master"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "commit.gpgsign", "false"]);
    let commit = |file: &str, content: &str, message: &str, minute: u64| {
        std::fs::write(path.join(file), content).unwrap();
        git(&path, &["add", file]);
        let date = format!("@{} +0000", 1_700_000_000 + minute * 60);
        let output = crate::git::git_command()
            .args(["commit", "-q", "-m", message])
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .current_dir(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    commit("f.txt", "a\nb\nc\n", "c1", 0);
    run(&["checkout", "-q", "-b", "feat"]);
    commit("f.txt", "a\nFEAT\nc\n", "feat1", 1);
    run(&["checkout", "-q", "master"]);
    commit("f.txt", "a\nMASTER\nc\n", "c2", 2);
    path
}

// `repository` pushed to `dir/remote.git` as origin, master and feat tracking their branches there.
fn with_remote(dir: &Path) -> PathBuf {
    let path = repository(dir);
    git(dir, &["init", "-q", "--bare", "-b", "master", "remote.git"]);
    let remote = dir.join("remote.git");
    git(
        &path,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&path, &["push", "-q", "-u", "origin", "master", "feat"]);
    // origin/HEAD, as a clone has: else git 2.48+ creates it on the first fetch
    git(&path, &["remote", "set-head", "origin", "master"]);
    path
}

// A commit made on `branch` of the remote, as pushed from another clone, adding `file`.
fn pushed_elsewhere(dir: &Path, branch: &str, file: &str) {
    let other = dir.join("other");
    if !other.exists() {
        git(dir, &["clone", "-q", "remote.git", "other"]);
        git(&other, &["config", "user.name", "o"]);
        git(&other, &["config", "user.email", "o@o"]);
        git(&other, &["config", "commit.gpgsign", "false"]);
    }
    git(&other, &["checkout", "-q", branch]);
    std::fs::write(other.join(file), "x\n").unwrap();
    git(&other, &["add", file]);
    git(&other, &["commit", "-q", "-m", file]);
    git(&other, &["push", "-q", "origin", branch]);
}

fn notices(app: &App) -> Vec<String> {
    app.shell
        .notices
        .iter()
        .map(|n| n.message.clone())
        .collect()
}

fn assert_notice(app: &App, part: &str) {
    let notices = notices(app);
    assert!(
        notices.iter().any(|n| n.contains(part)),
        "no notice saying {part:?} in {notices:?}"
    );
}

// What the commit list's title says the graph shows, besides all the history.
fn graph_note(app: &App) -> Option<String> {
    let note = app.shell.graph_filter_note(app.repository);
    note.map(|note| note.text().to_string())
}

// The files the comparison shows, None without one.
fn compared(app: &App) -> Option<Vec<String>> {
    match &app.view {
        View::Detail(view) if view.is_comparing() => {
            Some(view.changed_paths().into_iter().map(String::from).collect())
        }
        _ => None,
    }
}

fn draft(app: &App) -> String {
    match &app.view {
        View::LocalChanges(view) => view.state.snapshot().commit_draft_message(),
        _ => panic!("not on the local changes page"),
    }
}

// The file selected in the local changes page.
fn local_change_path(app: &App) -> Option<String> {
    match &app.view {
        View::LocalChanges(view) => view.state.snapshot().selected_path,
        _ => panic!("not on the local changes page"),
    }
}

// The file selected in the tree of the open details tab.
fn detail_path(app: &App) -> Option<String> {
    match &app.view {
        View::Detail(view) => view.selected_path(),
        _ => panic!("not in the commit details"),
    }
}

// The launch options

// The files picked, and a visual selection of them, stay over a refresh and a visit to the graph,
// as the commits picked do.
#[test]
fn test_local_changes_keep_their_picks_over_a_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for file in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(path.join(file), "new\n").unwrap();
    }
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let files = |shown: &'static str| {
        screen(move |screen| assert!(screen.contains(shown), "{shown:?} not in\n{screen}"))
    };
    harness.run(vec![
        keys("j v j"),
        files("2 picked"),
        keys("ctrl-r"),
        files("2 picked"),
        // still selecting from where it started
        keys("j"),
        files("3 picked"),
        keys("v tab tab"),
        files("3 picked"),
    ]);
}

// A notice goes once its time is up, on the app's clock, which the tests move on.
#[test]
fn test_a_notice_goes_once_its_time_is_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // shown 5 seconds from when it comes, on the clock moved on meanwhile
        sleep(4000),
        vec![Step::Event(Box::new(AppEvent::NotifyWarn(
            "careful".into(),
        )))],
        sleep(2000),
        check(|app| assert_eq!(notices(app), ["careful"])),
        sleep(4000),
        check(|app| assert!(notices(app).is_empty())),
    ]);
}

// The diff of the root row, of every file shown, follows a filter being typed once typing settles;
// it kept the files the filter hides until enter.
#[test]
fn test_root_diff_follows_a_filter_typed() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::create_dir(path.join("docs")).unwrap();
    for file in ["docs/guide.md", "docs/list.md"] {
        std::fs::write(path.join(file), "old\n").unwrap();
    }
    git(&path, &["add", "docs"]);
    git(&path, &["commit", "-q", "-m", "docs"]);
    for file in ["docs/guide.md", "docs/list.md"] {
        std::fs::write(path.join(file), "new\n").unwrap();
    }
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let guide = |shown: bool| {
        screen(move |screen| assert_eq!(screen.contains("── docs/guide.md"), shown, "{screen}"))
    };
    harness.run(vec![
        guide(true),
        keys("/ l i s t"),
        // not for each key
        guide(true),
        sleep(200),
        guide(false),
    ]);
}

// The wheel over the sidebar scrolls its rows alone, as over every list: it scrolled back to the
// selected ref, so it stopped once that reached the edge.
#[test]
fn test_wheel_scrolls_the_sidebar_past_its_selection() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..60 {
        git(&path, &["branch", &format!("b{i:02}")]);
    }
    let mut harness = Harness::new(&path, launch());
    // the row of the branch in the sidebar, not a hash containing it
    let shown = |branch: &'static str, expected: bool| {
        screen(move |screen| {
            let row = format!("  {branch}  ");
            assert_eq!(screen.contains(&row), expected, "{branch}\n{screen}");
        })
    };
    let mut steps = vec![keys("1 g"), shown("b00", true), shown("b59", false)];
    for _ in 0..30 {
        steps.push(mouse_at("[1] Branches", (2, 5), TestGesture::WheelDown));
    }
    steps.extend([shown("b59", true), shown("b00", false)]);
    harness.run(steps);
}

// The commits of a submodule a commit moves are scrolled in the details as on the local changes
// page: by the wheel, and by the keys once entered. Only the first ones could be read.
#[test]
fn test_submodule_commits_scroll_in_the_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let base = dir.path().join("base");
    std::fs::create_dir(&base).unwrap();
    git(&base, &["init", "-q", "-b", "main"]);
    let commit = |repository: &Path, message: &str| {
        let output = crate::git::git_command()
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(["commit", "-q", "--allow-empty", "-m", message])
            .env("GIT_COMMITTER_DATE", "2099-01-01 00:00:00 +0000")
            .current_dir(repository)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    commit(&base, "base");
    let url = base.to_str().unwrap();
    let allow = ["-c", "protocol.file.allow=always"];
    git(
        &path,
        &[&allow[..], &["submodule", "add", url, "sub"]].concat(),
    );
    git(&path, &["commit", "-q", "-m", "add sub"]);
    for i in 0..60 {
        commit(&path.join("sub"), &format!("subcommit{i:02}"));
    }
    git(&path, &["add", "sub"]);
    commit(&path, "bump");

    let shown = |first: bool, last: bool| {
        screen(move |screen| {
            let seen = ["subcommit59", "subcommit00"].map(|commit| screen.contains(commit));
            assert_eq!(seen, [first, last], "{screen}");
        })
    };
    let takes = |event, expected| {
        check(move |app: &App| assert_eq!(app.view.keys().takes(event), expected))
    };
    use crate::keybind::UserEvent::{Edit, Search, Select};
    let files = || detail_focus(DetailFocus::Files, DetailTab::Changes);
    let submodule = || detail_focus(DetailFocus::Submodule, DetailTab::Changes);
    let mut steps = vec![keys("3 ]"), files(), shown(true, false)];
    // entered: read-only, its keys only move through it
    steps.extend([
        keys("enter"),
        submodule(),
        keys("shift-g"),
        shown(false, true),
    ]);
    steps.extend([
        takes(Search, false),
        takes(Edit, false),
        takes(Select, false),
    ]);
    steps.extend([keys("g g"), shown(true, false)]);
    // kept through a reload
    steps.extend([outside_git(&["tag", "elsewhere"]), tick(), submodule()]);
    steps.extend([keys("esc"), files(), keys("ctrl-l"), submodule()]);
    steps.extend([keys("ctrl-h"), files()]);
    // the wheel, where it points
    steps.extend([0; 30].map(|_| mouse_on("added", TestGesture::WheelDown)));
    steps.extend([submodule(), shown(false, true)]);
    // a click on the files goes back to them
    steps.extend([mouse_on("M", TestGesture::Click), files()]);
    Harness::new(&path, launch()).run(steps);
}

// i ignores the picked files of the details with the cursor on the root row too: it took the key
// only on a file or directory, though it acts on the picks.
#[test]
fn test_ignore_picked_files_of_the_details_from_the_root_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let ignored =
        |path: &Path| std::fs::read_to_string(path.join(".gitignore")).unwrap_or_default();
    harness.run(vec![
        // c2 changed f.txt: picked, then back on the root row
        keys("3 ] j v v g g i"),
        check(move |app| assert_eq!(ignored(app.repository.path()), "/f.txt\n")),
    ]);
}

// A repository whose file `a` was replaced by a folder `a` holding `a/b`, uncommitted; or, `back`,
// whose folder `a` holding `a/b` was replaced by a file `a`.
fn replaced_repository(dir: &Path, back: bool) -> PathBuf {
    let path = repository(dir);
    let (before, after) = match back {
        false => ("a", "a/b"),
        true => ("a/b", "a"),
    };
    if let Some((folder, _)) = before.split_once('/') {
        std::fs::create_dir(path.join(folder)).unwrap();
    }
    std::fs::write(path.join(before), "x\n").unwrap();
    git(&path, &["add", before]);
    git(&path, &["commit", "-q", "-m", "before"]);
    match back {
        false => std::fs::remove_file(path.join("a")).unwrap(),
        true => std::fs::remove_dir_all(path.join("a")).unwrap(),
    }
    if let Some((folder, _)) = after.split_once('/') {
        std::fs::create_dir(path.join(folder)).unwrap();
    }
    std::fs::write(path.join(after), "y\n").unwrap();
    path
}

// A file deleted and a folder made in its place are one row, marked, acted on as both: they were a
// file row and a folder row of the same path, which picked each other, and discarding the file row
// deleted the new files of the folder, the popup saying only "a".
#[test]
fn test_file_replaced_by_a_folder_is_one_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = replaced_repository(dir.path(), false);
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    let staged = path.clone();
    harness.run(vec![
        screen(|screen| {
            assert_eq!(screen.matches("⇄ a").count(), 1, "{screen}");
            assert!(!screen.contains("D a"), "{screen}");
        }),
        keys("j"),
        screen(|screen| assert!(screen.contains("⇄ was a file, now a folder"), "{screen}")),
        keys("d"),
        screen(|screen| {
            let back = "a goes back to being a file: the folder and the files in it are deleted";
            assert!(screen.contains(back), "{screen}");
        }),
        keys("esc space"),
        check(move |_| {
            let staged = git(&staged, &["diff", "--cached", "--name-status"]);
            assert_eq!(staged, "D\ta\nA\ta/b\n");
        }),
    ]);
}

// A folder deleted and a file made in its place are one row too; ignoring it ignores the file and
// the folder alike, "/a": as a folder, "/a/" left the new file out.
#[test]
fn test_folder_replaced_by_a_file_is_one_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = replaced_repository(dir.path(), true);
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    let ignored = path.clone();
    harness.run(vec![
        keys("j"),
        screen(|screen| {
            assert!(screen.contains("⇄ a"), "{screen}");
            assert!(screen.contains("⇄ was a folder, now a file"), "{screen}");
        }),
        keys("i"),
        check(move |_| {
            let content = std::fs::read_to_string(ignored.join(".gitignore")).unwrap();
            assert_eq!(content, "/a\n");
        }),
    ]);
}

// A commit replacing a file with a folder shows them as one row in the details, the tab line
// saying which replaced which.
#[test]
fn test_commit_replacing_a_file_with_a_folder_is_one_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = replaced_repository(dir.path(), false);
    git(&path, &["add", "-A"]);
    git(&path, &["commit", "-q", "-m", "replaced"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("3 ]"),
        screen(|screen| {
            assert_eq!(screen.matches("⇄ a").count(), 1, "{screen}");
            assert!(!screen.contains("D a"), "{screen}");
        }),
        // from the first file, b, up to the row of a
        keys("k"),
        screen(|screen| assert!(screen.contains("⇄ was a file, now a folder"), "{screen}")),
    ]);
}

// The keys of the local changes page, pressed there: to the next and previous file and folder,
// a folder closed and opened, a file gone opened in the editor, and the blame and the timeline of
// a file changed. They were run on the page's state only, not through its keys.
#[test]
fn test_local_changes_keys_on_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "master"]);
    git(&path, &["config", "user.name", "t"]);
    git(&path, &["config", "user.email", "t@t"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    for dir in ["d1", "d2"] {
        std::fs::create_dir(path.join(dir)).unwrap();
    }
    for file in ["d1/a.txt", "d2/b.txt", "g.txt"] {
        std::fs::write(path.join(file), "one\n").unwrap();
    }
    git(&path, &["add", "-A"]);
    git(&path, &["commit", "-q", "-m", "c1"]);
    std::fs::write(path.join("d1/a.txt"), "two\n").unwrap();
    std::fs::write(path.join("d2/b.txt"), "two\n").unwrap();
    std::fs::remove_file(path.join("g.txt")).unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    let at = |expected: &'static str| {
        check(move |app| assert_eq!(local_change_path(app).as_deref(), Some(expected)))
    };
    harness.run(vec![
        keys("g g"),
        at(":/"),
        keys("] f"),
        at("d1/a.txt"),
        keys("] f"),
        at("d2/b.txt"),
        keys("[ f"),
        at("d1/a.txt"),
        keys("] shift-f"),
        at("d2"),
        // closed, the next row is past its file; opened again, its file
        keys("h j"),
        at("g.txt"),
        keys("k l j"),
        at("d2/b.txt"),
        // gone from the working tree, the editor isn't run
        keys("j e"),
        check(|app| assert_notice(app, "g.txt does not exist in the working tree")),
        // as of the last commit, a window over the page
        keys("g g ] f shift-b"),
        overlay("blame"),
        keys("esc esc shift-t"),
        overlay("timeline"),
    ]);
}

// m c on the local changes page goes on with the rebase stopped there, to its end.
#[test]
fn test_continue_key_on_the_page_goes_on_with_the_rebase() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let editor = "sed -i -e 's/^pick/edit/'";
    git(
        &path,
        &[
            "-c",
            &format!("sequence.editor={editor}"),
            "rebase",
            "-q",
            "-i",
            "HEAD~1",
        ],
    );
    assert!(path.join(".git/rebase-merge").exists());
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![
        keys("m c"),
        wait_for(|path| !path.join(".git/rebase-merge").exists()),
    ]);
}

// The commit box names the branch the commit goes to, where it fits, and a rebase the step it is at,
// following it, with either backend.
#[test]
fn test_commit_box_names_the_branch_and_the_step_of_a_rebase() {
    let local_changes = || Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let shows = |title: &'static str| screen(move |s| assert!(s.contains(title), "{title}\n{s}"));
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["commit", "-q", "--allow-empty", "-m", "c3"]);
    Harness::new(&path, local_changes()).run(vec![shows(" [3] Commit to master ─")]);
    git(
        &path,
        &[
            "-c",
            "sequence.editor=sed -i -e 's/^pick/edit/'",
            "rebase",
            "-q",
            "-i",
            "HEAD~2",
        ],
    );
    Harness::new(&path, local_changes()).run(vec![
        shows(" [3] Commit  amending · rebasing 1 of 2 "),
        keys("m c"),
        shows(" [3] Commit  amending · rebasing 2 of 2 "),
        keys("m c"),
        shows(" [3] Commit to master ─"),
    ]);

    // a name longer than the box, and conflicts
    let long: &'static str = "long".repeat(40).leak();
    git(&path, &["branch", "-m", long]);
    Harness::new(&path, local_changes()).run(vec![shows(" [3] Commit ─")]);
    let rebase = crate::git::git_command()
        .args(["rebase", "-q", "--apply", "feat"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(!rebase.status.success(), "{rebase:?}");
    let steps = git(&path, &["rev-list", "--count", "feat..ORIG_HEAD"]);
    let title: &'static str = format!(" [3] Commit  rebasing 1 of {} ", steps.trim()).leak();
    Harness::new(&path, local_changes()).run(vec![shows(title)]);
}

// The actions run three times or more come first in the keys list, the most used first, over
// quitting too; moving about isn't one, and each is listed once.
#[test]
fn test_keys_list_starts_with_the_actions_used_most() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let state = dir.path().join("state");
    let start = || {
        let mut harness = Harness::new(&path, launch());
        let ctx = Rc::get_mut(&mut harness.ctx).unwrap();
        ctx.usage = crate::usage::Usage::read(Some(&state)).into();
        ctx.state_dir = Some(state.clone());
        harness
    };
    let rows = |expected: &'static [&'static str]| {
        screen(move |s| {
            let blank = |row: &&str| row.trim_matches(['│', '█', ' ']).is_empty();
            let rows = s.lines().skip(2).filter(|row| !blank(row));
            let rows: Vec<&str> = rows.take(expected.len()).collect();
            for (row, text) in rows.iter().zip(expected) {
                assert!(row.contains(text), "{text}\n{s}");
            }
            for text in expected {
                assert_eq!(s.matches(text).count(), 1, "{text}\n{s}");
            }
        })
    };
    start().run(vec![
        keys("2 b esc esc b esc esc t esc esc t esc esc t esc esc j k j k j k"),
        keys("?"),
        rows(&["Most used", "New tag at the commit", "Selection"]),
        keys("esc b esc esc b esc esc q"),
    ]);
    start().run(vec![
        keys("2 ?"),
        rows(&["Most used", "New branch at", "New tag at", "Selection"]),
        // run from there, it counts too
        keys("enter"),
        check(|app| assert!(app.shell.dialog.is_some())),
    ]);
}

// With no local changes, the top right corner of their page says what to do next.
#[test]
fn test_hint_of_the_next_step_without_local_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let open = |steps| {
        let launch = Launch {
            page: StartPage::LocalChanges,
            ..launch()
        };
        Harness::new(&path, launch).run(steps);
    };
    let hint = |expected: &'static str| {
        check(move |app| {
            let bar = page_bar(app);
            let hint = bar.find("Hint: ").map_or("", |at| bar[at..].trim_end());
            assert_eq!(hint, expected, "{bar}");
        })
    };
    // nothing to pull or push
    open(vec![hint("")]);
    git(&path, &["commit", "-q", "--allow-empty", "-m", "c3"]);
    open(vec![
        hint("Hint: 1 commit to push: P"),
        // on the graph too, not under a window
        keys("tab"),
        hint("Hint: 1 commit to push: P"),
        keys("?"),
        hint(""),
    ]);
    pushed_elsewhere(dir.path(), "master", "other.txt");
    git(&path, &["fetch", "-q"]);
    open(vec![hint("Hint: 1 commit to push, 1 to pull: p")]);
    git(&path, &["reset", "-q", "--hard", "HEAD~1"]);
    open(vec![hint("Hint: 1 commit to pull: p")]);
    // with local changes
    std::fs::write(path.join("new.txt"), "").unwrap();
    open(vec![hint("")]);
    std::fs::remove_file(path.join("new.txt")).unwrap();
    // stopped before its commit, taking nothing of the other side
    git(&path, &["merge", "-q", "--no-commit", "-s", "ours", "feat"]);
    open(vec![
        hint("Hint: the merge waits for its commit: c"),
        keys("c enter"),
        wait_for(|path| !path.join(".git/MERGE_HEAD").exists()),
    ]);
    // stopped after picking its commit
    git(&path, &["reset", "-q", "--hard", "HEAD~1"]);
    git(
        &path,
        &[
            "-c",
            "sequence.editor=sed -i -e '1a break'",
            "rebase",
            "-q",
            "-i",
            "HEAD~1",
        ],
    );
    // with local changes too, and on the graph by going to their page
    std::fs::write(path.join("new.txt"), "").unwrap();
    open(vec![
        keys("tab"),
        hint("Hint: the rebase waits to be continued: tab"),
        keys("tab"),
        hint("Hint: the rebase waits to be continued: mc"),
        keys("m c"),
        wait_for(|path| !path.join(".git/rebase-merge").exists()),
    ]);
    // while conflicts are left, on the graph only: the files say so on their page
    git(&path, &["reset", "-q", "--hard", "origin/master~1"]);
    let rebase = crate::git::git_command()
        .args(["rebase", "-q", "feat"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(!rebase.status.success(), "{rebase:?}");
    open(vec![
        hint(""),
        keys("tab"),
        hint("Hint: 1 conflict to resolve: tab"),
    ]);
    git(&path, &["add", "f.txt"]);
    open(vec![hint("Hint: the rebase waits to be continued: mc")]);
}

// While an operation waits, the status bar has the key aborting it first, where it works, and no
// fetch.
#[test]
fn test_status_bar_says_how_to_abort() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let bar = |has: &'static [&'static str], lacks: &'static [&'static str]| {
        screen(move |s| {
            let bar = s.trim_end().lines().last().unwrap();
            assert!(has.iter().all(|text| bar.contains(text)), "{bar}");
            assert!(!lacks.iter().any(|text| bar.contains(text)), "{bar}");
        })
    };
    let run = |steps| Harness::new(&path, launch()).run(steps);
    run(vec![keys("tab"), bar(&["f fetch"], &["abort"])]);
    let merge = crate::git::git_command()
        .args(["merge", "-q", "feat"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(!merge.status.success(), "{merge:?}");
    run(vec![
        bar(&["? keys list"], &["abort", "fetch"]),
        keys("tab"),
        bar(&["ma abort • ? keys list"], &["fetch"]),
    ]);
}

// Typing a search counts its matches on every page; a filter, whose rows show, doesn't. The keys
// of the options say how they are set.
#[test]
fn test_typing_a_search_counts_the_matches() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let bar = |has: &'static str| {
        screen(move |s| {
            let bar = s.trim_end().lines().last().unwrap();
            assert!(bar.contains(has), "{has}\n{bar}");
        })
    };
    let found = || sleep(400);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // the commits, searched on another thread, by their subjects: hashes hold any letter
        keys("2 / ctrl-t"),
        typing("c"),
        found(),
        bar("/c  2 matches"),
        bar("ctrl-t subject • ctrl-g smart-case • ctrl-x substring • enter apply"),
        typing("1"),
        found(),
        bar("/c1  1 match "),
        typing("zz"),
        found(),
        bar("/c1zz  no matches"),
        keys("ctrl-x ctrl-g"),
        bar("ctrl-g case-sensitive • ctrl-x fuzzy"),
        keys("ctrl-x ctrl-g esc"),
        // the refs
        keys("1 /"),
        typing("feat"),
        bar("/feat  1 match "),
        typing("x"),
        bar("/featx  no matches"),
        keys("esc 2 tab /"),
        typing("zz"),
        screen(|s| assert!(!s.contains("no matches"), "{s}")),
        // the diff
        keys("esc enter /"),
        typing("changed"),
        bar("/changed  1 match "),
    ]);
}

// Committing with nothing staged says how to stage, when there is a file to.
#[test]
fn test_nothing_staged_says_how_to_stage() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let commit = |expected: &'static str| {
        let steps = vec![
            keys("tab c"),
            typing("x"),
            keys("esc c"),
            check(move |app| {
                let shown = notices(app);
                assert!(shown.iter().any(|n| n == expected), "{shown:?}");
            }),
        ];
        Harness::new(&path, launch()).run(steps);
    };
    commit("Nothing staged to commit");
    std::fs::write(path.join("f.txt"), "z\n").unwrap();
    commit("Nothing staged to commit, stage a file with space");
}

// The popup discarding files lists them with the lines changed in each, the first ones only; one
// discarding lines of the diff lists none.
#[test]
fn test_discard_lists_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "z\nz\n").unwrap();
    std::fs::write(path.join("new.txt"), "n\n").unwrap();
    let launch = || Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let shows = |text: &'static str| screen(move |s| assert!(s.contains(text), "{text}\n{s}"));
    let lacks = |text: &'static str| screen(move |s| assert!(!s.contains(text), "{text}\n{s}"));
    Harness::new(&path, launch()).run(vec![
        shows("M f.txt +2 -3"),
        keys("d"),
        shows("│   M f.txt +2 -3  "),
        shows("│   ? new.txt  "),
        shows("git restore --quiet -- f.txt; git clean"),
        lacks("more"),
        keys("esc j enter d"),
        shows("Discard the unstaged hunk of f.txt"),
        lacks("│   M f.txt"),
    ]);
    for i in 0..8 {
        std::fs::write(path.join(format!("new{i}.txt")), "n\n").unwrap();
    }
    Harness::new(&path, launch()).run(vec![keys("d"), shows("│   … and 4 more  ")]);
}

// A popup losing work with what is chosen is red, its border and its button.
#[test]
fn test_popups_losing_work_are_red() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let button = "[Confirm]";
    let looks = |red: bool| {
        check(move |app| {
            let theme = &app.ctx.color_theme;
            let color = if red {
                theme.status_error_fg
            } else {
                theme.accent_fg
            };
            let area = Rect::new(0, 0, 100, 30);
            let mut buf = ratatui::buffer::Buffer::empty(area);
            let popup = crate::widget::git_dialog::GitDialogWidget::new(popup(app), &app.ctx);
            ratatui::widgets::Widget::render(popup, area, &mut buf);
            let row = |y| -> String { (0..100).map(|x| buf[(x, y)].symbol()).collect() };
            let (y, at) = (0..30)
                .find_map(|y| {
                    row(y)
                        .find(button)
                        .map(|at| (y, row(y)[..at].chars().count()))
                })
                .unwrap_or_else(|| panic!("no {button}"));
            assert_eq!(buf[(at as u16, y)].fg, color, "{button}");
            let corner = row(y).chars().position(|c| c == '╰').unwrap();
            assert_eq!(buf[(corner as u16, y)].fg, color, "{button}");
        })
    };
    Harness::new(&path, launch()).run(vec![
        keys("shift-u"),
        looks(false),
        // to soft, then hard
        keys("l"),
        looks(false),
        keys("l"),
        looks(true),
        keys("esc b"),
        typing("x"),
        looks(false),
        keys("esc esc d"),
        looks(true),
    ]);
}

// D diffs two refs: three picked in the sidebar say so, rather than diffing two of them.
#[test]
fn test_diff_of_three_refs_picked_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["branch", "third"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("1 g v j j v shift-d"),
        check(|app| assert_notice(app, "Diff compares two refs, 3 are picked")),
    ]);
}

#[test]
fn test_launch_on_local_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![check(|app| {
        assert!(matches!(app.view, View::LocalChanges(_)));
    })]);
}

// ` shows the files of the focused panel as a list of their paths, and back in their folders;
// the other section keeps its own.
#[test]
fn test_files_shown_as_a_list() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::create_dir(path.join("sub")).unwrap();
    for name in ["sub/new", "top"] {
        std::fs::write(path.join(name), "x\n").unwrap();
    }
    git(&path, &["add", "top"]);
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        screen(|screen| assert!(!screen.contains("sub/new"), "{screen}")),
        keys("`"),
        screen(|screen| assert!(screen.contains("? sub/new"), "{screen}")),
        keys("2"),
        keys("`"),
        keys("1"),
        // the unstaged files stay a list
        screen(|screen| assert!(screen.contains("? sub/new"), "{screen}")),
        keys("`"),
        screen(|screen| assert!(!screen.contains("sub/new"), "{screen}")),
    ]);
}

// `/` filters the files of the stash popup, typed as in every file tree.
#[test]
fn test_filter_the_stash_popup() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for name in ["keep1", "keep2", "other"] {
        std::fs::write(path.join(name), "x\n").unwrap();
    }
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let mut steps = vec![keys("s"), keys("esc"), keys("j"), keys("/")];
    steps.push(typing("keep"));
    steps.push(keys("enter"));
    steps.push(screen(|screen| {
        assert!(screen.contains("filter: keep"), "{screen}");
        assert!(!screen.contains("[•] ? other"), "{screen}");
    }));
    // the first file shown
    steps.push(keys("space"));
    steps.push(keys("esc"));
    steps.push(screen(|screen| {
        assert!(
            screen.contains("[ ] ? keep1") && screen.contains("[•] ? other"),
            "{screen}"
        );
    }));
    harness.run(steps);
}

// The wheel scrolls the files of the stash popup it is on, the selection staying.
#[test]
fn test_wheel_scrolls_the_stash_popup() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..15 {
        std::fs::write(path.join(format!("new{i:02}")), "x\n").unwrap();
    }
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        keys("s"),
        screen(|screen| assert!(screen.contains("[•] ? new00"), "{screen}")),
        // off the files, it scrolls nothing
        mouse_on("Message", TestGesture::WheelDown),
        screen(|screen| assert!(screen.contains("[•] ? new00"), "{screen}")),
        mouse_at("[•] ? new03", (6, 0), TestGesture::WheelDown),
        screen(|screen| assert!(!screen.contains("[•] ? new00"), "{screen}")),
        // still typing the message
        typing("m"),
        screen(|screen| assert!(screen.contains("‹ m ›"), "{screen}")),
    ]);
}

#[test]
fn test_a_key_after_moving_acts_on_the_diff_moved_to() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("g.txt"), "g\n").unwrap();
    git(&path, &["add", "g.txt"]);
    git(&path, &["commit", "-q", "-m", "g"]);
    std::fs::write(path.join("f.txt"), "F\n").unwrap();
    std::fs::write(path.join("g.txt"), "G\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        check(|app| assert_eq!(local_change_path(app), Some(":/".into()))),
        // the diff of g.txt loads in the background after j: the keys after it wait for it
        keys_at_once("j j enter enter space"),
        check(|app| assert_eq!(local_change_path(app), Some("g.txt".into()))),
    ]);
    let staged = git(&path, &["diff", "--cached"]);
    // the first changed line of g.txt, nothing of f.txt
    assert!(
        staged.contains("-g") && !staged.contains("f.txt"),
        "{staged}"
    );
}

// Keys pressed while what they act on loads are kept, see `Kept`, rather than waiting with the
// screen frozen: a key after them follows them, and they run in order once it is loaded; esc drops
// them, acting at once too (see `test_keys_wait_for_the_blame_opening`), and ctrl-c still quits.
#[test]
fn test_keys_kept_run_in_order_and_esc_drops_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("g.txt"), "g\n").unwrap();
    git(&path, &["add", "g.txt"]);
    git(&path, &["commit", "-q", "-m", "g"]);
    std::fs::write(path.join("f.txt"), "F\n").unwrap();
    std::fs::write(path.join("g.txt"), "G\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let key = |name: &str| AppEvent::Key(parse_key_event(name).unwrap());
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        // as if j j waited: space follows them, staging g.txt, not the root row
        vec![Step::Act(Box::new(move |app| {
            let kept = &mut app.shell.app_status.kept;
            kept.extend(["j", "j"].map(|j| Kept::Key(parse_key_event(j).unwrap())));
            app.handle_event(key("space"));
            assert_eq!(app.shell.app_status.kept.len(), 3);
        }))],
        check(|app| assert!(app.shell.app_status.kept.is_empty())),
        // esc drops them: nothing more staged
        vec![Step::Act(Box::new(move |app| {
            let kept = &mut app.shell.app_status.kept;
            kept.extend(["k", "space"].map(|k| Kept::Key(parse_key_event(k).unwrap())));
            app.handle_event(key("esc"));
            assert!(app.shell.app_status.kept.is_empty());
        }))],
    ]);
    assert_eq!(staged(&path).trim(), "g.txt");
    // ctrl-c quits past them
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![vec![Step::Act(Box::new(move |app| {
        let kept = &mut app.shell.app_status.kept;
        kept.push_back(Kept::Key(parse_key_event("j").unwrap()));
        app.handle_event(key("ctrl-c"));
    }))]]);
    assert!(harness.quit);
}

// ` in a diff shows every diff side by side, or in one column; on the files it still shows them
// in their folders or as a list. A line staged while split is the line selected, on its side.
#[test]
fn test_split_diff_toggles_in_the_diff_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("g.txt"), "let x = 1;\n").unwrap();
    git(&path, &["add", "g.txt"]);
    git(&path, &["commit", "-q", "-m", "g"]);
    std::fs::write(path.join("g.txt"), "let x = 2;\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        keys("`"),
        check(|app| assert_eq!(app.ctx.diff_layout.get(), DiffLayout::Unified)),
        keys("j enter `"),
        check(|app| assert_eq!(app.ctx.diff_layout.get(), DiffLayout::Split)),
        // the removed line beside the added one replacing it
        screen(|screen| {
            let row = screen
                .lines()
                .find(|l| l.contains("1 let x = 1;"))
                .unwrap_or_default();
            assert!(row.contains("1 let x = 2;"), "{screen}");
        }),
        // j stays on the old side, which has no other line; l goes to the added line beside it,
        // staged alone
        keys("enter j l space"),
    ]);
    let staged = git(&path, &["diff", "--cached"]);
    assert!(
        staged.contains("+let x = 2;") && !staged.contains("-let x = 1;"),
        "{staged}"
    );
}

// In the changes tab, the keys on the files act while the diff of the one moved to loads; those
// going into it wait for it.
#[test]
fn test_keys_on_the_details_files_dont_wait_for_the_diff() {
    use UserEvent::*;
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // the newest commit, the first row, changing two files: each has a diff of its own
    std::fs::write(path.join("g.txt"), "g\n").unwrap();
    std::fs::write(path.join("h.txt"), "h\n").unwrap();
    git(&path, &["add", "g.txt", "h.txt"]);
    let commit = crate::git::git_command()
        .args(["commit", "-q", "-m", "gh"])
        .env("GIT_COMMITTER_DATE", "@4000000000 +0000")
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(commit.status.success(), "{commit:?}");
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("3 ]"),
        vec![Step::Act(Box::new(|app| {
            app.handle_event(AppEvent::Key(parse_key_event("j").unwrap()));
            // as drawing does, before it polls what loads
            app.view.load_in_background();
            assert!(app.view.waits_for(Confirm) && app.view.waits_for(FocusRight));
            for event in [ShortCopy, ToggleSelect, Search, Unknown] {
                assert!(!app.view.waits_for(event), "{event:?}");
            }
        }))],
    ]);
}

// More context in the changes tab loads the diff again on another thread, its selection kept.
#[test]
fn test_more_context_in_the_details_loads_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("3 ] enter"),
        vec![Step::Act(Box::new(|app| {
            app.handle_event(AppEvent::Key(parse_key_event("+").unwrap()));
            assert!(app.view.is_loading());
        }))],
        check(|app| {
            let View::Detail(view) = &app.view else {
                panic!("no details")
            };
            assert_eq!(view.focus(), DetailFocus::Pane);
        }),
    ]);
}

#[test]
fn test_a_key_after_moving_in_the_details_acts_on_the_diff_moved_to() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // from the root row to f.txt, whose diff loads in the background: enter waits for it
        keys("3 ]"),
        keys_at_once("j enter"),
        check(|app| {
            let View::Detail(view) = &app.view else {
                panic!("no details")
            };
            assert_eq!(view.focus(), DetailFocus::Pane);
        }),
        screen(|text| assert!(!text.contains("Loading…"), "{text}")),
    ]);
}

#[test]
fn test_a_key_after_staging_acts_on_the_files_reloaded() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("g.txt"), "g\n").unwrap();
    git(&path, &["add", "g.txt"]);
    git(&path, &["commit", "-q", "-m", "g"]);
    std::fs::write(path.join("f.txt"), "F\n").unwrap();
    std::fs::write(path.join("g.txt"), "G\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        // f.txt staged, the files reload in the background: the second space waits for them,
        // then stages g.txt, on the row f.txt left
        keys_at_once("j space space"),
    ]);
    let staged = git(&path, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "f.txt\ng.txt\n");
}

#[test]
fn test_a_key_after_moving_to_another_commit_acts_on_its_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("g.txt"), "g\n").unwrap();
    git(&path, &["add", "g.txt"]);
    // the newest, the first row
    let commit = crate::git::git_command()
        .args(["commit", "-q", "-m", "g"])
        .env("GIT_COMMITTER_DATE", "@4000000000 +0000")
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // the changes of g, the newest commit, then the next one, which changed f.txt: its files
        // load in the background after J, j to its file waits for them, enter for its diff
        keys("3 ] j"),
        check(|app| assert_eq!(detail_path(app), Some("g.txt".into()))),
        keys_at_once("shift-j j enter"),
        check(|app| {
            let View::Detail(view) = &app.view else {
                panic!("no details")
            };
            assert_eq!(view.focus(), DetailFocus::Pane);
            assert_eq!(detail_path(app), Some("f.txt".into()));
        }),
    ]);
}

// A key moving through the files after one moving to another commit, or to the files tab, before
// a frame is drawn: it waits for the files loading in the background, rather than loading them
// with the screen frozen.
#[rstest::rstest]
#[case::another_commit("shift-j")]
#[case::files_tab("]")]
fn test_moving_in_the_files_after_another_commit_waits_for_them(#[case] first: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("3 ] j"),
        vec![Step::Act(Box::new(move |app| {
            for key in [first, "j"] {
                let key = parse_key_event(key).unwrap();
                app.handle_event(AppEvent::Key(key));
            }
            assert_eq!(app.shell.app_status.kept.len(), 1);
        }))],
    ]);
}

#[test]
fn test_several_notices_show_until_dismissed() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let event = |e: AppEvent| vec![Step::Event(Box::new(e))];
    harness.run(vec![
        event(AppEvent::NotifyWarn("first".into())),
        event(AppEvent::NotifyError("second".into())),
        event(AppEvent::NotifyWarn("third".into())),
        check(|app| assert_eq!(notices(app), ["first", "second", "third"])),
        keys(","),
        check(|app| assert!(notices(app).is_empty())),
    ]);
}

#[test]
fn test_sidebar_focused_shrunk_and_grown_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let mode = |focused, collapsed| {
        check(move |app: &App| {
            assert_eq!(app.shell.sidebar_focused(), focused);
            assert_eq!(app.sidebar_collapsed(), collapsed);
        })
    };
    harness.run(vec![
        mode(false, false),
        keys("1"),
        mode(true, false),
        // again, it shrinks and the page has the focus
        keys("1"),
        mode(false, true),
        keys("1"),
        mode(true, false),
        keys("2"),
        mode(false, false),
    ]);
}

#[test]
fn test_sidebar_only_beside_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let focused =
        |focused| check(move |app: &App| assert_eq!(app.shell.sidebar_focused(), focused));
    harness.run(vec![
        keys("1"),
        focused(true),
        // the local changes page takes the focus from it, and has none to give it
        keys("tab"),
        check(|app| assert!(matches!(app.view, View::LocalChanges(_)))),
        focused(false),
        keys("1 ctrl-h"),
        focused(false),
        // back on the graph, the sidebar has it
        keys("tab"),
        focused(true),
    ]);
}

// What covers the app: "none", "help", "blame", "timeline" or "log".
fn overlay(expected: &'static str) -> Vec<Step> {
    check(move |app: &App| {
        let shown = match &app.shell.overlay {
            None => "none",
            Some(super::Overlay::Help(_)) => "help",
            Some(super::Overlay::File(super::FileWindow::Blame(_))) => "blame",
            Some(super::Overlay::File(super::FileWindow::Timeline(_))) => "timeline",
            Some(super::Overlay::CommandLog(_)) => "log",
        };
        assert_eq!(shown, expected);
    })
}

// The page bar, as text.
fn page_bar(app: &App) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(SIZE.0, 1)).unwrap();
    let frame = terminal.draw(|f| app.render_page_bar(f, f.area())).unwrap();
    frame.buffer.content.iter().map(|c| c.symbol()).collect()
}

#[test]
fn test_page_bar_names_the_window_over_the_pages() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let named = |name: &'static str| {
        check(move |app| {
            let bar = page_bar(app);
            assert!(bar.contains(name), "no {name:?} in {bar:?}");
        })
    };
    harness.run(vec![
        keys("?"),
        named("Keys"),
        // the command log has no key, it is run from the keys list
        keys("/"),
        typing("git commands run"),
        keys("enter enter"),
        named("Command Log"),
        keys("esc 3 [ shift-b"),
        named("Blame"),
        named("f.txt"),
        // back to the commit shown, then closed
        keys("esc esc shift-t"),
        named("Timeline"),
    ]);
}

#[test]
fn test_command_log_keys_like_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    let copy_named = |expected: &'static str| {
        check(move |app| {
            let hints = app.shown_keys(app.local_hints());
            let copy = hints.iter().find(|k| k.action == "copy").unwrap();
            assert_eq!(copy.keys, expected);
        })
    };
    harness.run(vec![
        // y starts copying there too, the popup listing what finishes it
        keys("@"),
        overlay("log"),
        copy_named("yy"),
        keys("y"),
        check(|app| {
            assert_eq!(app.shell.app_status.pending_keys.len(), 1);
            let next: Vec<(String, String)> = app
                .keys_popup_keys()
                .into_iter()
                .map(|k| (k.keys, k.action))
                .collect();
            assert_eq!(next, [("y".to_string(), "copy".to_string())]);
        }),
        keys("y"),
        check(|app| assert!(app.shell.app_status.pending_keys.is_empty())),
        keys("esc"),
        // named the same over a diff, where y y copies the lines
        keys("tab enter @"),
        overlay("log"),
        copy_named("yy"),
    ]);
}

#[test]
fn test_help_and_command_log_cover_the_app_one_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("?"),
        overlay("help"),
        // one panel, like the command log's, scrolled with its scrollbar
        screen(|screen| {
            assert!(screen.contains("╭ Keys "), "{screen}");
            let thumb = screen.lines().any(|l| l.ends_with('█'));
            assert!(thumb, "{screen}");
        }),
        // the keys list takes the keys
        keys("tab"),
        overlay("help"),
        keys("esc"),
        overlay("none"),
        // the command log has no key, it is run from the keys list
        keys("? /"),
        typing("git commands run"),
        keys("enter enter"),
        overlay("log"),
        keys("?"),
        overlay("log"),
        keys("esc"),
        overlay("none"),
    ]);
}

// The fetch on launch

#[test]
fn test_launch_fetch_shows_what_it_fetched() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    pushed_elsewhere(dir.path(), "master", "new.txt");
    let fetched =
        |path: &Path| git(path, &["log", "-1", "--format=%s", "origin/master"]) == "new.txt\n";
    let mut harness = Harness::new(
        &path,
        Launch {
            fetch: true,
            ..launch()
        },
    );
    harness.run(vec![
        wait_for(fetched),
        // the refs moved, the app reloads
        tick(),
        check(|app| {
            let head = app.repository.resolve("origin/master").unwrap();
            assert!(app.repository.commit(&head).is_some());
            assert!(notices(app).is_empty());
        }),
    ]);
    assert_eq!(harness.loads.get(), 2);
}

#[test]
fn test_launch_fetch_bringing_nothing_reloads_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let fetched = |path: &Path| path.join(".git/FETCH_HEAD").exists();
    let mut harness = Harness::new(
        &path,
        Launch {
            fetch: true,
            ..launch()
        },
    );
    harness.run(vec![wait_for(fetched), tick(), tick()]);
    assert_eq!(harness.loads.get(), 1);
}

#[test]
fn test_launch_fetch_holds_no_command_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    // a remote slow to answer
    git(
        &path,
        &[
            "config",
            "remote.origin.uploadpack",
            "sleep 2; git-upload-pack",
        ],
    );
    let mut harness = Harness::new(
        &path,
        Launch {
            fetch: true,
            ..launch()
        },
    );
    harness.run(vec![
        keys("f"),
        check(|app| {
            assert!(app.shell.dialog.is_some(), "{:?}", notices(app));
            assert!(app.ctx.running_tasks.borrow().is_empty());
        }),
    ]);
}

// Like lazygit, a git command doesn't wait for another, nor do the changes made meanwhile: a
// tag is made and a file staged while a fetch from a slow remote runs. Quitting meanwhile waits
// for both commands, and quits once the last is done.
#[test]
fn test_commands_run_beside_a_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    git(
        &path,
        &[
            "config",
            "remote.origin.uploadpack",
            "sleep 2; git-upload-pack",
        ],
    );
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![vec![Step::Act(Box::new(|app| {
        app.handle_event(AppEvent::StartTask(super::fetch_all_task()));
        let tag = crate::git::GitTask::new(
            crate::git::GitCommand::Tag,
            &["t1"],
            "Tagging".into(),
            "Tagged".into(),
        );
        app.handle_event(AppEvent::StartTask(tag));
        assert_eq!(app.ctx.running_tasks.borrow().iter().count(), 2);
        app.repository.work_tree().stage_paths(&["f.txt"]).unwrap();
        app.handle_event(AppEvent::Quit);
        // the warning it sends, the fetch still running
        while let Some(event) = app.ec.try_recv() {
            assert!(app.handle_event(event).is_none());
        }
        assert_notice(
            app,
            "Quitting once Fetching all remotes and Tagging finish,",
        );
    }))]]);
    assert!(harness.quit);
    assert_eq!(git(&path, &["tag", "--list"]), "t1\n");
    assert_eq!(git(&path, &["diff", "--cached", "--name-only"]), "f.txt\n");
}

// `git status` failing on launch, like on a required filter failing, is told rather than showing
// no local changes.
#[test]
fn test_launch_tells_git_status_failing() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join(".git/info/attributes"), "f.txt filter=broken\n").unwrap();
    git(&path, &["config", "filter.broken.clean", "exit 1"]);
    git(&path, &["config", "filter.broken.required", "true"]);
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![check(|app| assert_notice(app, "git status failed"))]);
}

// A ref changed outside while the local changes are staged doesn't reload meanwhile, which would
// drop the staging and its error: it reloads once staged.
#[test]
fn test_no_reload_while_staging() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // staging f.txt takes long, then fails, once `.git/fail` is there; git status runs the filter
    // too (since git 2.98), which goes on listing f.txt
    std::fs::write(path.join(".git/info/attributes"), "f.txt filter=slow\n").unwrap();
    let slow = "test -e .git/fail && rm .git/fail && sleep 1 && exit 1; cat";
    git(&path, &["config", "filter.slow.clean", slow]);
    git(&path, &["config", "filter.slow.required", "true"]);
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        keys("j"),
        vec![Step::Act(Box::new(|app| {
            std::fs::write(app.repository.path().join(".git/fail"), "").unwrap();
            app.handle_event(AppEvent::Key(parse_key_event("space").unwrap()));
            assert!(app.view.is_files_loading());
            git(app.repository.path(), &["branch", "outside"]);
            let refs = refs_snapshot(app.repository.path(), app.repository.git_files()).unwrap();
            app.handle_event(AppEvent::RefsSnapshot(refs, Default::default()));
            assert!(!app.is_reloading());
        }))],
        check(|app| assert_notice(app, "git add failed")),
        // the check skipped, made again once staged
        tick(),
    ]);
    assert_eq!(harness.loads.get(), 2);
}

// A file changed outside shows right away: its files come laid out in their trees from the thread
// loading them, which takes long with many of them, see `FilesSnapshot`.
#[test]
fn test_files_changed_outside_come_with_their_trees() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        vec![Step::Act(Box::new(|app| {
            let (path, git_dir) = (app.repository.path(), app.repository.git_files());
            std::fs::write(path.join("f.txt"), "changed\n").unwrap();
            let files = FilesSnapshot::load(path, git_dir).unwrap();
            let rows = files.trees[0].rows(|_| true, |_| true);
            assert_eq!(rows.iter().map(|r| &*r.path).collect::<Vec<_>>(), ["f.txt"]);
            app.handle_event(AppEvent::FilesTick(files, Default::default()));
            assert!(!app.view.is_files_loading());
        }))],
        screen(|text| assert!(text.contains("f.txt"), "{text}")),
    ]);
}

#[test]
fn test_launch_fetch_failing_says_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    // its own, to find its fetch in the command log every test writes to
    let nowhere = dir.path().join("nowhere").display().to_string();
    git(&path, &["remote", "set-url", "origin", &nowhere]);
    let mut harness = Harness::new(
        &path,
        Launch {
            fetch: true,
            ..launch()
        },
    );
    // once it failed, which only the command log tells
    let failed = move |_: &Path| {
        let log = crate::git::command_log();
        log.iter().any(|c| !c.ok && c.output.contains(&nowhere))
    };
    harness.run(vec![
        wait_for(failed),
        tick(),
        check(|app| assert!(notices(app).is_empty())),
    ]);
}

// The reloads for changes made outside the app

#[test]
fn test_reload_waits_for_the_popup_to_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("f"),
        outside_git(&["update-ref", "refs/remotes/origin/elsewhere", "HEAD"]),
        tick(),
        check(|app| assert!(app.shell.dialog.is_some())),
        keys("esc"),
        tick(),
        check(|app| assert!(app.repository.resolve("origin/elsewhere").is_some())),
    ]);
    assert_eq!(harness.loads.get(), 2);
}

#[test]
fn test_moving_while_reloading_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // j comes while the first reload runs, which the second one makes stale
        keys_at_once("ctrl-r j ctrl-r"),
        check(|app| {
            assert!(!app.is_reloading());
            let state = app.view.as_list_state().unwrap();
            assert_eq!(state.cursor().selected(), 1);
        }),
    ]);
    // the first, and both reloads, the stale one dropped; stopped, it may end after the other
    assert!([2, 3].contains(&harness.loads.get()));
}

// A reload asked for again stops the one running, which is no longer used.
#[test]
fn test_reload_asked_again_stops_the_one_running() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![vec![Step::Act(Box::new(|app| {
        app.handle_event(AppEvent::Reload);
        let first = app.shell.reload.as_ref().unwrap().cancel.clone();
        assert!(!first.is_cancelled());
        app.handle_event(AppEvent::Reload);
        assert!(first.is_cancelled());
    }))]]);
}

#[test]
fn test_reload_failing_keeps_the_app_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let broken = |path: &Path| path.join(".git/refs/heads/broken");
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        keys("3"),
        typing("keep me"),
        keys("esc"),
        // a branch to an object that doesn't exist
        outside(move |path| {
            std::fs::write(broken(path), "1234567890123456789012345678901234567890\n").unwrap()
        }),
        tick(),
        check(|app| {
            assert_notice(app, "git rev-list failed: fatal: bad object");
            assert_eq!(draft(app), "keep me");
        }),
        // not again until the refs change
        tick(),
        outside(move |path| std::fs::remove_file(broken(path)).unwrap()),
        tick(),
        check(|app| assert_eq!(draft(app), "keep me")),
    ]);
    // the first, the failing one, and once fixed
    assert_eq!(harness.loads.get(), 3);
}

// The keys of the whole app

#[test]
fn test_ctrl_c_quits() {
    for steps in ["ctrl-c", "/ ctrl-c", "tab ctrl-c"] {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        let mut harness = Harness::new(&path, launch());
        harness.run(vec![keys(steps)]);
        assert!(harness.quit, "{steps}");
    }
}

// q quits from the menu and the popups too: it is only ever the key quitting the app.
#[test]
fn test_q_quits_from_the_menu_and_popups() {
    for open in ["menu", "popup"] {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        let mut harness = Harness::new(&path, launch());
        let opening = match open {
            "menu" => mouse_on("c2", TestGesture::RightClick),
            _ => keys("b esc"),
        };
        harness.run(vec![opening, keys("q")]);
        assert!(harness.quit, "{open}");
    }
}

// Comparing refs diffed from the sidebar, and commits diffed in the graph

// Diffs feat with HEAD from the sidebar.
fn compare_feat() -> Vec<Step> {
    let mut steps = keys("1 g shift-d");
    steps.extend(check(|app| {
        assert_eq!(graph_note(app).as_deref(), Some("master ↔ feat"));
        assert_eq!(compared(app), Some(vec!["f.txt".to_string()]));
    }));
    steps
}

#[test]
fn test_compare_takes_the_branch_not_its_tag() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // a tag with the branch's name, at master: git takes the tag for the short name
    git(&path, &["tag", "feat", "master"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![compare_feat()]);
}

#[test]
fn test_sidebar_branch_shows_its_commit_not_its_tags() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let feat = git(&path, &["rev-parse", "feat"]).trim().to_string();
    // a tag with the branch's name, at another commit
    git(&path, &["tag", "feat", "master"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // from c2, the first row; enter shows the branch on the graph, which doesn't follow the
        // sidebar by default
        keys("1 g enter"),
        check(move |app| {
            let state = app.view.as_list_state().unwrap();
            assert_eq!(state.selected_commit_hash().as_str(), feat);
        }),
    ]);
}

// A ref selects the row of its commit, found through the graph: a detached HEAD, a stash; one
// whose commit a folded merge hides leaves the selection as it is.
#[test]
fn test_refs_select_the_rows_of_their_commits() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    let merge = CommitHash::from(git(&path, &["rev-parse", "HEAD"]).trim());
    let c1 = git(&path, &["rev-parse", "master~1"]).trim().to_string();
    std::fs::write(path.join("f.txt"), "stashed\n").unwrap();
    git(&path, &["stash", "-q"]);
    let stash = git(&path, &["rev-parse", "stash@{0}"]).trim().to_string();
    git(&path, &["checkout", "-q", "--detach", "master~1"]);
    let mut harness = Harness::new(&path, launch());
    let select = |name: &'static str, expected: String| {
        vec![Step::Act(Box::new(move |app: &mut App| {
            let View::List(view) = &mut app.view else {
                panic!("no commit list")
            };
            view.select_ref(name);
            let state = app.view.as_list_state().unwrap();
            assert_eq!(state.selected_commit_hash().as_str(), expected, "{name}");
        }))]
    };
    harness.run(vec![
        select("HEAD", c1.clone()),
        select("stash@{0}", stash.clone()),
        vec![Step::Event(Box::new(AppEvent::FoldMerge {
            commit: merge,
            fold: crate::graph::Fold::Folded,
        }))],
        // feat1, brought in by the merge, is no longer shown: the stash stays selected
        check(move |app| {
            let state = app.view.as_list_state().unwrap();
            assert!(!state.subjects().contains(&"feat1"));
        }),
        select("refs/heads/feat", stash),
    ]);
}

#[test]
fn test_compare_follows_the_reloads_until_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        compare_feat(),
        keys("ctrl-r"),
        check(|app| assert_eq!(compared(app), Some(vec!["f.txt".to_string()]))),
        // feat moved in another terminal, the comparison follows it
        outside(|path| {
            git(path, &["checkout", "-q", "feat"]);
            std::fs::write(path.join("new.txt"), "x\n").unwrap();
            git(path, &["add", "new.txt"]);
            git(path, &["commit", "-q", "-m", "feat2"]);
            git(path, &["checkout", "-q", "master"]);
        }),
        tick(),
        check(|app| {
            let paths = vec!["f.txt".to_string(), "new.txt".to_string()];
            assert_eq!(compared(app), Some(paths));
        }),
        keys("esc"),
        check(|app| {
            assert_eq!(compared(app), None);
            assert_eq!(graph_note(app), None);
        }),
    ]);
}

#[test]
fn test_reload_keeps_the_graph_width_of_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        check(|app| assert_eq!(app.ctx.graph.borrow().cell_width_type, CellWidthType::Double)),
        // branches made in another terminal, too many side by side for the terminal's width
        outside(|path| {
            use std::io::Write;
            let master = git(path, &["rev-parse", "master"]);
            let stream: String = (0..SIZE.0)
                .map(|i| {
                    let message = format!("fan{i}");
                    format!(
                        "commit refs/heads/fan{i}\ncommitter a <b> 0 +0000\ndata {}\n{message}\nfrom {}\n\n",
                        message.len(),
                        master.trim()
                    )
                })
                .collect();
            let mut import = crate::git::git_command()
                .args(["fast-import", "--quiet"])
                .current_dir(path)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            import.stdin.take().unwrap().write_all(stream.as_bytes()).unwrap();
            assert!(import.wait().unwrap().success());
        }),
        // reloaded, the graph is cut like on a resize, instead of the app quitting
        keys("ctrl-r"),
        check(|app| assert_eq!(app.ctx.graph.borrow().cell_width_type, CellWidthType::Double)),
    ]);
}

#[test]
fn test_compare_of_a_ref_gone_ends() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        compare_feat(),
        outside_git(&["branch", "-q", "-D", "feat"]),
        tick(),
        check(|app| {
            assert_notice(app, "Cannot diff master and feat, one of them is gone");
            assert_eq!(compared(app), None);
            assert_eq!(graph_note(app), None);
        }),
    ]);
}

#[test]
fn test_compare_ends_on_the_local_changes_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        compare_feat(),
        keys("tab"),
        check(|app| {
            assert!(matches!(app.view, View::LocalChanges(_)));
            assert_eq!(graph_note(app), None);
        }),
        keys("tab"),
        check(|app| assert_eq!(graph_note(app), None)),
    ]);
}

#[test]
fn test_files_keys_do_nothing_in_their_diff() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // the files of the changes tab reset a file; their diff doesn't
        keys("3 ] u"),
        check(|app| assert!(app.shell.dialog.is_some())),
        keys("esc enter u"),
        check(|app| assert!(app.shell.dialog.is_none())),
    ]);
}

#[test]
fn test_keys_unlisted_where_they_only_warn() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let listed = |hints: Vec<KeyHint>, short: &str| hints.iter().any(|(_, s)| s == short);
    harness.run(vec![
        // no remote: push, pull and fetch say so, unlisted
        check(move |app| assert!(!listed(app.app_keys().hints(), "push"))),
        keys("p"),
        check(|app| assert_notice(app, "No remotes configured, add one with a on Remotes")),
        // with a commit picked, the commands of one commit ask to clear it, unlisted
        keys(", v"),
        check(move |app| assert!(!listed(app.view.keys().hints(), "new branch"))),
        keys("b"),
        check(|app| {
            assert_notice(
                app,
                "works on the selected commit, clear the picked ones first",
            )
        }),
    ]);
}

#[test]
fn test_details_list_only_their_own_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let shown = |app: &App| -> Vec<String> {
        app.view
            .keys()
            .hints()
            .into_iter()
            .map(|(_, s)| s)
            .collect()
    };
    harness.run(vec![
        // the files of the changes tab, not the commit list above them
        keys("3 ]"),
        check(move |app| {
            let shown = shown(app);
            assert!(shown.contains(&"copy path".to_string()), "{shown:?}");
            assert!(!shown.contains(&"copy hash".to_string()), "{shown:?}");
            assert!(!shown.contains(&"details".to_string()), "{shown:?}");
        }),
        // and the other way round
        keys("2"),
        check(move |app| {
            let shown = shown(app);
            assert!(shown.contains(&"copy hash".to_string()), "{shown:?}");
            assert!(!shown.contains(&"copy path".to_string()), "{shown:?}");
        }),
    ]);
}

#[test]
fn test_commands_moving_head_unlisted_while_an_operation_waits() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let listed = |app: &App, short: &str| app.view.keys().hints().iter().any(|(_, s)| s == short);
    harness.run(vec![
        // feat1: the commit checked out has nothing to check out
        keys("j"),
        check(move |app| assert!(listed(app, "checkout"))),
        // a merge stopped, as git leaves it: the keys follow the repository as loaded, which the
        // next check of the refs reloads
        outside(|path| {
            let head = git(path, &["rev-parse", "HEAD"]);
            std::fs::write(path.join(".git/MERGE_HEAD"), head).unwrap();
        }),
        check(move |app| assert!(listed(app, "checkout"))),
        vec![Step::RefsTick],
        check(move |app| {
            assert!(!listed(app, "checkout"));
            // the others stay
            assert!(listed(app, "new branch"));
        }),
        keys("space"),
        check(|app| assert_notice(app, "A merge is in progress")),
    ]);
}

#[test]
fn test_operation_started_outside_reloads_on_the_refs_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let aborts = |app: &App| app.view.keys().takes(crate::keybind::UserEvent::Abort);
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        check(move |app| assert!(!aborts(app))),
        // a merge stopped, as git leaves it, which moves no ref and changes no file
        outside(|path| {
            let head = git(path, &["rev-parse", "HEAD"]);
            std::fs::write(path.join(".git/MERGE_HEAD"), head).unwrap();
        }),
        // seen by the frequent check of the refs, without waiting for the local changes
        vec![Step::RefsTick],
        check(move |app| assert!(aborts(app))),
    ]);
}

#[test]
fn test_checks_skipped_under_a_popup_run_once_it_closes() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    // the pokes asking the refresher to check right away
    let (poke, poked) = std::sync::mpsc::channel();
    harness.ec.set_refresher(poke);
    let poked = Rc::new(poked);
    let (before, after) = (poked.clone(), poked);
    harness.run(vec![
        // the popup of a reset pauses reloading, the check of the refs and files is skipped
        keys("G shift-u"),
        tick(),
        check(move |_| assert!(before.try_recv().is_err())),
        // closing it checks again right away, rather than on the next tick
        keys("esc"),
        check(move |_| assert!(after.try_recv().is_ok())),
    ]);
}

#[test]
fn test_no_file_keys_on_a_commit_without_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // the newest, first in the graph
    let status = crate::git::git_command()
        .args(["commit", "-q", "--allow-empty", "-m", "empty"])
        .env("GIT_COMMITTER_DATE", "2099-01-01 00:00:00 +0000")
        .env("GIT_AUTHOR_DATE", "2099-01-01 00:00:00 +0000")
        .current_dir(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("3 ]"),
        check(|app| {
            let shown: Vec<String> = app
                .view
                .keys()
                .hints()
                .into_iter()
                .map(|(_, s)| s)
                .collect();
            for short in [
                "select hunks",
                "search",
                "filter",
                "copy path",
                "ignore",
                "copy link",
            ] {
                assert!(!shown.contains(&short.to_string()), "{short} in {shown:?}");
            }
        }),
    ]);
}

#[test]
fn test_no_other_diff_while_one_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    // in the commit list over the diff, picking and diffing say why they don't work
    harness.run(vec![
        compare_feat(),
        keys("2 v"),
        check(|app| assert_notice(app, "Close the diff first (esc) to pick other commits")),
        keys(", shift-d"),
        check(|app| assert_notice(app, "A diff is open, close it first (esc)")),
        keys(", shift-l"),
        check(|app| assert_notice(app, "A diff is open, close it first (esc)")),
    ]);
}

#[test]
fn test_compare_gives_the_branch_only_graph_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("shift-l"),
        check(|app| assert_eq!(graph_note(app).as_deref(), Some("master only"))),
        compare_feat(),
        keys("esc"),
        check(|app| assert_eq!(graph_note(app).as_deref(), Some("master only"))),
    ]);
}

#[test]
fn test_no_branch_only_of_a_branch_without_commits() {
    use crate::keybind::UserEvent::{ActiveBranchOnly, ThisBranchOnly};
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["checkout", "-q", "--orphan", "fresh"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        check(|app| assert!(!app.view.keys().takes(ActiveBranchOnly))),
        // fresh, first in the branches, then feat: no current branch's, on any row
        keys("1 g"),
        check(|app| assert!(!app.sidebar_keys().takes(ActiveBranchOnly))),
        keys("j"),
        check(|app| assert!(!app.sidebar_keys().takes(ActiveBranchOnly))),
        // feat's own
        vec![Step::Act(Box::new(|app| app.run_event(ThisBranchOnly)))],
        check(|app| assert_eq!(graph_note(app).as_deref(), Some("feat only"))),
        // back to all of them from the graph
        keys("2"),
        check(|app| assert!(app.view.keys().takes(ActiveBranchOnly))),
        keys("shift-l"),
        check(|app| assert_eq!(graph_note(app), None)),
    ]);
}

#[test]
fn test_branch_only_of_the_sidebar_branch() {
    use crate::keybind::UserEvent::ThisBranchOnly;
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let this = || vec![Step::Act(Box::new(|app| app.run_event(ThisBranchOnly)))];
    harness.run(vec![
        // feat, above master: L the current branch's, this branch only feat's
        keys("1 g shift-l"),
        check(|app| assert_eq!(graph_note(app).as_deref(), Some("master only"))),
        this(),
        check(|app| assert_eq!(graph_note(app).as_deref(), Some("feat only"))),
        // another branch shows its commits instead, the same one all of them again
        keys("j"),
        this(),
        check(|app| assert_eq!(graph_note(app).as_deref(), Some("master only"))),
        this(),
        check(|app| assert_eq!(graph_note(app), None)),
        // none in a tab without rows
        keys("]"),
        check(|app| assert!(!app.sidebar_keys().takes(ThisBranchOnly))),
        // L the current branch's there too
        keys("shift-l"),
        check(|app| {
            assert!(matches!(
                app.shell.graph_filter,
                GraphFilter::BranchOnly(None)
            ));
            assert_eq!(graph_note(app).as_deref(), Some("master only"));
        }),
        keys("[ g"),
        this(),
        check(|app| assert_eq!(graph_note(app).as_deref(), Some("feat only"))),
        // its commits only are loaded
        check(|app| {
            let subjects: Vec<&str> = app
                .repository
                .all_commits()
                .iter()
                .map(|c| c.subject.as_str())
                .collect();
            assert_eq!(subjects, ["feat1", "c1"]);
        }),
    ]);
}

#[test]
fn test_space_in_the_sidebar_checks_out_and_applies() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "stashed\n").unwrap();
    git(&path, &["stash", "push", "-q", "-m", "wip"]);
    let mut harness = Harness::new(&path, launch());
    let command = |app: &App| {
        let popup = app.shell.dialog.as_ref().expect("no popup");
        popup.dialog.command().unwrap().unwrap().commands[0].to_string()
    };
    harness.run(vec![
        // a branch is checked out, as on the graph
        keys("1 g space"),
        check(move |app| assert_eq!(command(app), "checkout feat")),
        keys("esc"),
        // a stash is applied
        keys("] ] ] space"),
        check(move |app| assert_eq!(command(app), "stash apply stash@{0}")),
        // in the popup, v no longer toggles the checkbox; space does
        keys("v"),
        check(move |app| assert_eq!(command(app), "stash apply stash@{0}")),
        keys("space"),
        check(move |app| assert_eq!(command(app), "stash apply --index stash@{0}")),
    ]);
}

#[test]
fn test_space_on_a_stash_in_the_graph_applies_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "stashed\n").unwrap();
    git(&path, &["stash", "push", "-q", "-m", "wip"]);
    let mut harness = Harness::new(&path, launch());
    let command = |app: &App| {
        let popup = app.shell.dialog.as_ref().expect("no popup");
        popup.dialog.command().unwrap().unwrap().commands[0].to_string()
    };
    // space listed once, under what it does
    let space = |short: &'static str| {
        check(move |app| {
            let hints = app.view.keys().hints();
            let with_space: Vec<&str> = hints
                .iter()
                .filter(|(events, _)| events.contains(&crate::keybind::UserEvent::Select))
                .map(|(_, s)| s.as_str())
                .collect();
            assert_eq!(with_space, [short]);
        })
    };
    harness.run(vec![
        // the stash, the newest commit
        keys("g g"),
        space("apply"),
        keys("space"),
        check(move |app| assert_eq!(command(app), "stash apply stash@{0}")),
        keys("esc"),
        // the same from the commit list over the details
        keys("enter 2 space"),
        check(move |app| assert_eq!(command(app), "stash apply stash@{0}")),
        keys("esc esc"),
        // other commits are checked out, feat1 past the one checked out
        keys("j j"),
        space("checkout"),
    ]);
}

#[test]
fn test_graph_page_opens_on_the_sidebar() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("tab tab"),
        check(|app| assert!(app.shell.sidebar_focused())),
        // shrunk out of the way, it stays so
        keys("1 tab tab"),
        check(|app| assert!(!app.shell.sidebar_focused())),
    ]);
}

#[test]
fn test_sidebar_search_opens_folders_and_steps_through_matches() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["branch", "fix/deep"]);
    git(&path, &["tag", "deep-tag"]);
    let mut harness = Harness::new(&path, launch());
    let selected = |expected: RefSelection| {
        check(move |app| assert_eq!(app.shell.sidebar.selection(), expected))
    };
    let branch = |name: &str| RefSelection::Ref(NamedRef::Branch(name.into()));
    let tag = |name: &str| RefSelection::Ref(NamedRef::Tag(name.into()));
    harness.run(vec![
        // in the closed fix folder: opened to select it
        keys("1 g /"),
        typing("deep"),
        selected(branch("fix/deep")),
        keys("enter"),
        check(|app| {
            let said = &app.shell.app_status.status_line;
            assert!(
                matches!(
                    said,
                    StatusLine::SearchResult {
                        outcome: SearchOutcome::Found {
                            index: 1,
                            total: 2,
                            ..
                        },
                        ..
                    }
                ),
                "{said:?}"
            );
        }),
        // the tag, in the closed tags section, and round to the branch
        keys("n"),
        selected(tag("deep-tag")),
        keys("n"),
        selected(branch("fix/deep")),
        keys("shift-n"),
        selected(tag("deep-tag")),
        // esc clears the search first, then leaves the sidebar
        keys("esc"),
        check(|app| assert!(app.shell.sidebar.query().search().is_none())),
        check(|app| assert!(app.shell.sidebar_focused())),
        keys("esc"),
        check(|app| assert!(!app.shell.sidebar_focused())),
    ]);
}

#[test]
fn test_tabs_from_git_show_as_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("x\ty.txt"), "x\n").unwrap();
    git(&path, &["add", "-A"]);
    git(
        &path,
        &["commit", "-q", "-m", "sub\tject\n\n\tindented body"],
    );
    std::fs::write(path.join("f.txt"), "stashed\n").unwrap();
    git(&path, &["stash", "push", "-q", "-m", "st\tash"]);
    std::fs::write(path.join("un\ttracked"), "u\n").unwrap();
    let shows = |texts: &'static [&'static str]| {
        screen(move |screen| {
            for text in texts {
                assert!(screen.contains(text), "{text:?} not in\n{screen}");
            }
        })
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // ratatui drops a tab: drawn as four spaces, like the diffs and the previews
        shows(&["sub    ject", "st    ash"]),
        keys("j enter"),
        shows(&["sub    ject", "    indented body", "x    y.txt"]),
        keys("esc"),
        keys("1 ] ] ] l"),
        shows(&["On master: st    ash"]),
        keys("esc tab"),
        shows(&["un    tracked"]),
    ]);
}

// Text pasted after a key kept, like / pressed while what it acts on loads, waits for it, and
// is typed into the search it opens, rather than dropped as pasted where nothing is typed.
#[test]
fn test_paste_after_a_key_kept_follows_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        vec![Step::Act(Box::new(|app| {
            let key = KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);
            app.shell
                .app_status
                .kept
                .push_back(Kept::Event(UserEvent::Search, key));
            app.handle_event(AppEvent::Paste("f.t".into()));
        }))],
        check(|app| {
            let said = &app.shell.app_status.status_line;
            assert!(
                matches!(said, StatusLine::Input { message, .. } if message == "filter: f.t"),
                "{said:?}"
            );
        }),
    ]);
}

// The search of the commits runs on another thread once typing settles: the keys typed into it
// don't wait, and n, pressed before the matches are found, waits for them, then goes to the next.
#[test]
fn test_n_waits_for_the_search_typed_before() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "master"]);
    for (i, subject) in ["fix one", "plain", "fix two"].iter().enumerate() {
        let date = format!("@{} +0000", 1_700_000_000 + i * 60);
        let output = crate::git::git_command()
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q"])
            .args(["--allow-empty", "-m", subject])
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .current_dir(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let subject = |app: &App| {
        let state = app.view.as_list_state().unwrap();
        app.repository
            .commit(state.selected_commit_hash())
            .unwrap()
            .subject
            .clone()
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("2"),
        check(move |app| assert_eq!(subject(app), "fix two")),
        vec![Step::Act(Box::new(|app| {
            let press = |app: &mut App, keys: &[&str]| {
                for key in keys {
                    app.handle_event(AppEvent::Key(parse_key_event(key).unwrap()));
                }
            };
            // typed and kept, it waits for typing to settle, no search running for each key
            press(app, &["/", "f", "i", "x", "enter"]);
            assert!(app.view.settles_at().is_some());
            // n starts it, waiting for its matches
            press(app, &["n"]);
            assert!(app.view.settles_at().is_none());
        }))],
        check(move |app| assert_eq!(subject(app), "fix one")),
    ]);
}

#[test]
fn test_paste_is_typed() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    std::fs::write(path.join("a.txt"), "new\n").unwrap();
    let paste = |text: &'static str| {
        vec![Step::Act(Box::new(move |app: &mut App| {
            app.ec.send(AppEvent::Paste(text.into()));
        }))]
    };
    let shows = |texts: &'static [&'static str]| {
        screen(move |screen| {
            for text in texts {
                assert!(screen.contains(text), "{text:?} not in\n{screen}");
            }
        })
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // on the graph, nothing is typed: the text isn't taken for keys, `q` quitting
        paste("q"),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        // into a search, applied once it is all typed
        keys("/"),
        paste("feat"),
        check(|app| {
            let View::List(view) = &app.view else {
                panic!("no commit list")
            };
            let state = view.as_list_state();
            let hash = state.selected_commit_hash();
            assert_eq!(app.repository.commit(hash).unwrap().subject, "feat1");
        }),
        // a newline is a space instead of applying it
        paste("c2\nx"),
        check(|app| assert!(app.is_typing())),
        keys("esc"),
        // into the filter of the files of the local changes page too
        keys("tab /"),
        paste("f.t"),
        check(|app| {
            let said = &app.shell.app_status.status_line;
            assert!(
                matches!(said, StatusLine::Input { message, .. } if message == "filter: f.t"),
                "{said:?}"
            );
        }),
        keys("esc"),
        // into the commit message, as typed: the tab and the new lines in the description, without
        // the tab switching to the summary
        keys("3"),
        // terminals send a newline as \r, some as \r\n
        paste("summary\rfn main() {\r\n\tcall();\n}"),
        keys("esc"),
        shows(&["summary", "fn main() {", "    call();"]),
        check(|app| {
            let View::LocalChanges(view) = &app.view else {
                panic!("no local changes page")
            };
            assert_eq!(
                view.state.snapshot().commit_draft_message(),
                "summary\n\nfn main() {\n\tcall();\n}"
            );
        }),
    ]);
}

// A popup with no text being typed takes no pasted text: its keys in it ran it, `c` in the commit
// popup committing.
#[test]
fn test_paste_into_a_popup_not_typing_is_no_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let head = git(&path, &["rev-parse", "HEAD"]);
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        keys("space 3"),
        typing("msg"),
        keys("esc c"),
        check(|app| assert!(app.visible_dialog().is_some() && !app.is_typing())),
        vec![Step::Act(Box::new(|app: &mut App| {
            app.ec.send(AppEvent::Paste("c".into()));
        }))],
        check(|app| assert!(app.visible_dialog().is_some(), "the popup ran")),
    ]);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), head);
}

// In a comparison, y y on the commit list copied the commit compared, not the one selected, unlike
// the commit list everywhere else.
#[test]
fn test_commit_keys_of_the_list_in_a_comparison_act_on_its_selection() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let copied = dir.path().join("copied");
    let mut harness = Harness::new(&path, launch());
    let ctx = Rc::get_mut(&mut harness.ctx).unwrap();
    let command = format!("cat > '{}'", copied.display());
    ctx.core_config.external.clipboard = crate::config::ClipboardConfig::Custom {
        commands: vec!["sh".into(), "-c".into(), command],
    };
    // feat1 compared, then c1 selected in the list
    harness.run(vec![keys("j shift-d 2 j y y")]);
    let c1 = git(&path, &["rev-parse", "--short=7", "master~1"]);
    assert_eq!(std::fs::read_to_string(&copied).unwrap(), c1.trim());
}

// A panel's number is offered only where it moves the focus, as in blame and the timeline: 2 and 3
// for the list and the details; their tabs have none.
#[test]
fn test_details_panel_numbers_only_where_they_move() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let takes = |numbers: &'static [usize]| {
        check(move |app| {
            let keys = app.view.keys();
            let taken = (1..=5).filter(|n| keys.takes(UserEvent::FocusPanel(*n)));
            assert_eq!(taken.collect::<Vec<_>>(), numbers);
        })
    };
    harness.run(vec![
        keys("2"),
        takes(&[3]),
        keys("3"),
        detail_focus(DetailFocus::Info, DetailTab::Info),
        takes(&[2]),
        // the tabs with ] and [, 3 back to the one left; no key of old
        keys("] 2"),
        takes(&[3]),
        keys("4 5"),
        detail_focus(DetailFocus::List, DetailTab::Changes),
        keys("3"),
        detail_focus(DetailFocus::Files, DetailTab::Changes),
        keys("]"),
        detail_focus(DetailFocus::Files, DetailTab::Files),
        keys("]"),
        detail_focus(DetailFocus::Info, DetailTab::Info),
        keys("esc j shift-d"),
        takes(&[2]),
    ]);
}

#[test]
fn test_half_page_jump_in_the_sidebar() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..60 {
        git(&path, &["branch", &format!("b{i:02}")]);
    }
    let mut harness = Harness::new(&path, launch());
    let selected = |name: &'static str| {
        check(move |app| {
            let selection = app.shell.sidebar.selection();
            assert_eq!(selection, RefSelection::Ref(NamedRef::Branch(name.into())));
        })
    };
    harness.run(vec![
        keys("1 g"),
        selected("b00"),
        // half of the 36 rows shown
        keys("ctrl-d"),
        selected("b18"),
        keys("ctrl-d ctrl-u"),
        selected("b18"),
    ]);
}

#[test]
fn test_half_page_jump_in_the_local_changes_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..30 {
        std::fs::write(path.join(format!("u{i:02}.txt")), "x\n").unwrap();
    }
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let first = Rc::new(RefCell::new(None));
    let jumped = Rc::new(RefCell::new(None));
    let record_first = first.clone();
    let record_jumped = jumped.clone();
    let compare = (first.clone(), jumped.clone());
    let back = first.clone();
    harness.run(vec![
        check(move |app| *record_first.borrow_mut() = local_change_path(app)),
        // half of the rows shown, like the other lists
        keys("ctrl-d"),
        check(move |app| *record_jumped.borrow_mut() = local_change_path(app)),
        check(move |_app| {
            let (first, jumped) = &compare;
            assert!(first.borrow().is_some());
            assert_ne!(*jumped.borrow(), *first.borrow());
        }),
        keys("ctrl-u"),
        check(move |app| assert_eq!(local_change_path(app), *back.borrow())),
    ]);
}

#[test]
fn test_half_page_jump_in_the_details_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "master"]);
    git(&path, &["config", "user.name", "t"]);
    git(&path, &["config", "user.email", "t@t"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    for i in 0..30 {
        std::fs::write(path.join(format!("f{i:02}.txt")), "x\n").unwrap();
    }
    git(&path, &["add", "."]);
    git(&path, &["commit", "-q", "-m", "many"]);
    let mut harness = Harness::new(&path, launch());
    let first = Rc::new(RefCell::new(None));
    let jumped = Rc::new(RefCell::new(None));
    let record_first = first.clone();
    let record_jumped = jumped.clone();
    let compare = (first.clone(), jumped.clone());
    let back = first.clone();
    harness.run(vec![
        // the files of the changes tab, focused
        keys("3 ]"),
        check(move |app| *record_first.borrow_mut() = detail_path(app)),
        keys("ctrl-d"),
        check(move |app| *record_jumped.borrow_mut() = detail_path(app)),
        check(move |_app| {
            let (first, jumped) = &compare;
            assert!(first.borrow().is_some());
            assert_ne!(*jumped.borrow(), *first.borrow());
        }),
        keys("ctrl-u"),
        check(move |app| assert_eq!(detail_path(app), *back.borrow())),
    ]);
}

#[test]
fn test_page_keys_move_the_details_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "master"]);
    git(&path, &["config", "user.name", "t"]);
    git(&path, &["config", "user.email", "t@t"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    for i in 0..30 {
        std::fs::write(path.join(format!("f{i:02}.txt")), "x\n").unwrap();
    }
    git(&path, &["add", "."]);
    git(&path, &["commit", "-q", "-m", "many"]);
    let mut harness = Harness::new(&path, launch());
    let first = Rc::new(RefCell::new(None));
    let jumped = Rc::new(RefCell::new(None));
    let record_first = first.clone();
    let record_jumped = jumped.clone();
    let compare = (first.clone(), jumped.clone());
    harness.run(vec![
        // the files tab, its tree focused: the page keys move the files, not the hidden info tab
        keys("3 ["),
        draw(),
        check(move |app| *record_first.borrow_mut() = detail_path(app)),
        keys("ctrl-f"),
        check(move |app| *record_jumped.borrow_mut() = detail_path(app)),
        check(move |_app| {
            let (first, jumped) = &compare;
            assert!(first.borrow().is_some());
            assert_ne!(*jumped.borrow(), *first.borrow());
        }),
    ]);
}

// The details show their files as they were left, as a list or a tree, once refreshed or opened
// again.
#[test]
fn test_details_keep_their_tree_view() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let views = |app: &App| match &app.view {
        View::Detail(view) => {
            let views = view.tree_views();
            (views.changes, views.files)
        }
        _ => panic!("not in the commit details"),
    };
    let both = (TreeView::List, TreeView::List);
    harness.run(vec![
        keys("3 ]"),
        keys("`"),
        keys("]"),
        keys("`"),
        check(move |app| assert_eq!(views(app), both)),
        keys("ctrl-r"),
        check(move |app| assert_eq!(views(app), both)),
        keys("esc"),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        keys("3 ["),
        check(move |app| assert_eq!(views(app), both)),
    ]);
}

// The details keep their filter across a refresh, and while the local changes page shows.
#[test]
fn test_details_keep_their_filter() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let filter = |app: &App| match &app.view {
        View::Detail(view) => view.queries().changes_filter,
        _ => panic!("not in the commit details"),
    };
    let kept = || Some("f".to_string());
    harness.run(vec![
        keys("3 ]"),
        keys("/"),
        keys("f"),
        keys("enter"),
        check(move |app| assert_eq!(filter(app), kept())),
        keys("ctrl-r"),
        check(move |app| assert_eq!(filter(app), kept())),
        keys("tab"),
        check(|app| assert!(matches!(app.view, View::LocalChanges(_)))),
        keys("tab"),
        check(move |app| assert_eq!(filter(app), kept())),
    ]);
}

// The filters of the changes and the files stay on another commit, which the trees keep.
#[test]
fn test_details_keep_their_filters_on_another_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let filters = |changes: Option<&'static str>, files: Option<&'static str>| {
        check(move |app| match &app.view {
            View::Detail(view) => {
                let queries = view.queries();
                assert_eq!(queries.changes_filter.as_deref(), changes);
                assert_eq!(queries.files_filter.as_deref(), files);
            }
            _ => panic!("not in the commit details"),
        })
    };
    harness.run(vec![
        keys("3 ] / f enter"),
        filters(Some("f"), None),
        keys("2 j"),
        filters(Some("f"), None),
        keys("3 ] / x enter"),
        keys("2 k"),
        filters(Some("f"), Some("x")),
        // esc clears the filter of the tab shown only
        keys("3 esc"),
        filters(Some("f"), None),
    ]);
}

#[test]
fn test_fold_merge() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    git(&path, &["branch", "-q", "-d", "feat"]);
    let mut harness = Harness::new(&path, launch());
    let shown = |count: usize, folded: usize| {
        check(move |app| {
            let View::List(view) = &app.view else {
                panic!("no commit list")
            };
            assert_eq!(view.as_list_state().position(), (1, count));
            assert_eq!(app.shell.folded_merges.len(), folded);
        })
    };
    harness.run(vec![
        // the merge, selected; right does nothing while it is unfolded
        keys("l"),
        shown(4, 0),
        // feat1, only it brought in, goes
        keys("h"),
        shown(3, 1),
        keys("h"),
        shown(3, 1),
        keys("l"),
        shown(4, 0),
    ]);
    // the graph is drawn again, the repository isn't loaded again
    assert_eq!(harness.loads.get(), 1);
}

// v on c1, up to the merge and the merge folded: the selection goes on from c1. feat1, no longer
// shown, is unpicked, as commits a reload no longer shows are.
#[test]
fn test_visual_selection_goes_on_over_a_fold() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    git(&path, &["branch", "-q", "-d", "feat"]);
    let mut harness = Harness::new(&path, launch());
    let shown = |visual: bool, picked: usize, total: usize| {
        check(move |app| {
            let View::List(view) = &app.view else {
                panic!("no commit list")
            };
            let state = view.as_list_state();
            assert_eq!(state.is_visual(), visual);
            assert_eq!(state.picked_commit_hashes().len(), picked);
            assert_eq!(state.position().1, total);
        })
    };
    harness.run(vec![
        keys("j j j v k k k"),
        shown(true, 4, 4),
        keys("h"),
        shown(true, 3, 3),
        // from c1 to c2: nothing it picked before the fold is unpicked
        keys("j"),
        shown(true, 3, 3),
        keys("v"),
        shown(false, 3, 3),
    ]);
}

#[test]
fn test_fold_merge_laid_out_before_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // a branch of its own, below the merge, to delete in another terminal
    let date = "@1700000180 +0000";
    let output = crate::git::git_command()
        .args([
            "commit-tree",
            "master^{tree}",
            "-p",
            "master",
            "-m",
            "other1",
        ])
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .current_dir(&path)
        .output()
        .unwrap();
    git(
        &path,
        &[
            "branch",
            "other",
            String::from_utf8(output.stdout).unwrap().trim(),
        ],
    );
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    git(&path, &["branch", "-q", "-d", "feat"]);
    // the repository a layout was made of, and the layout
    type Stale = Option<(Arc<crate::git::Repository>, GraphLayout)>;
    let stale: Rc<RefCell<Stale>> = Rc::default();
    let (keep, send) = (stale.clone(), stale);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("h"),
        check(|app| assert_eq!(app.shell.folded_merges.len(), 1)),
        // the graph laid out on another thread meanwhile, from the repository before the reload
        vec![Step::Act(Box::new(move |app: &mut App| {
            let folded = app.shell.folded_merges.clone();
            let layout =
                GraphLayout::calc(app.repository, None, &folded, &Default::default()).unwrap();
            keep.replace(Some((Arc::clone(app.repository), layout)));
        }))],
        outside_git(&["branch", "-q", "-D", "other"]),
        keys("ctrl-r"),
        check(|app| {
            assert!(app
                .repository
                .all_commits()
                .iter()
                .all(|c| c.subject != "other1"))
        }),
        // landing after the reload, laid out of commits it no longer has
        vec![Step::Act(Box::new(move |app: &mut App| {
            let (from, layout) = send.take().unwrap();
            let layout = Box::new(layout);
            app.ec.send(AppEvent::Regraphed { from, layout });
        }))],
        check(|app| assert_eq!(app.shell.folded_merges.len(), 1)),
    ]);
}

#[test]
fn test_fold_merge_draws_over_the_last_frame() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    git(&path, &["branch", "-q", "-d", "feat"]);
    // what the next frame clears before it is drawn
    let clears = |clear: PendingClear| {
        vec![Step::Act(Box::new(move |app: &mut App| {
            assert_eq!(app.frame_clear(), clear);
        }))]
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // a frame drawn, from scratch
        clears(PendingClear::Screen),
        clears(PendingClear::None),
        keys("h"),
        // the rows that changed are drawn again over it, not the whole screen
        check(|app| assert_eq!(app.shell.folded_merges.len(), 1)),
        clears(PendingClear::None),
    ]);
}

#[test]
fn test_reload_draws_over_the_last_frame() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let clears = |clear: PendingClear| {
        vec![Step::Act(Box::new(move |app: &mut App| {
            assert_eq!(app.frame_clear(), clear);
        }))]
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        clears(PendingClear::Screen),
        clears(PendingClear::None),
        // a commit made outside, the repository loaded again
        outside_git(&["commit", "-q", "--allow-empty", "-m", "c3"]),
        tick(),
        clears(PendingClear::None),
    ]);
    assert_eq!(harness.loads.get(), 2);
}

#[test]
fn test_fold_merge_while_reloading_or_laying_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    git(&path, &["branch", "-q", "-d", "feat"]);
    let mut harness = Harness::new(&path, launch());
    let shown = |count: usize, folded: usize| {
        check(move |app| {
            assert!(!app.is_reloading() && !app.is_loading());
            let View::List(view) = &app.view else {
                panic!("no commit list")
            };
            assert_eq!(view.as_list_state().position(), (1, count));
            assert_eq!(app.shell.folded_merges.len(), folded);
        })
    };
    harness.run(vec![
        // the reload lays the graph out with the merge unfolded, as it was asked before the
        // fold: that layout isn't used, the merge stays folded
        keys_at_once("ctrl-r h"),
        shown(3, 1),
        // unfolded while the folded layout runs: that one is dropped
        keys_at_once("l h l"),
        shown(4, 0),
    ]);
}

// The reload landing with the graph laid out before a merge was folded shows it, then lays it
// out again folded in the background, rather than on the thread drawing. The merge is folded
// without laying it out while the reload runs, so only a layout after it can show it.
#[test]
fn test_fold_while_reloading_lays_out_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    let merge = CommitHash::from(git(&path, &["rev-parse", "HEAD"]).trim());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        vec![Step::Act(Box::new(move |app| {
            app.handle_event(AppEvent::Reload);
            app.shell.folded_merges.insert(merge);
        }))],
        check(|app| {
            let View::List(view) = &app.view else {
                panic!("no commit list")
            };
            assert_eq!(view.as_list_state().folded().len(), 1);
        }),
    ]);
    assert_eq!(harness.regraphs.get(), 1);
}

// Folding again while the graph is laid out stops that layout, which is laid out again for the
// merges folded now; folded back as shown, none runs.
#[test]
fn test_folding_again_stops_the_layout_running() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    let merge = CommitHash::from(git(&path, &["rev-parse", "HEAD"]).trim());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![vec![Step::Act(Box::new(move |app| {
        let fold = |fold| AppEvent::FoldMerge {
            commit: merge.clone(),
            fold,
        };
        app.handle_event(fold(crate::graph::Fold::Folded));
        let first = app.shell.regraph.as_ref().unwrap().cancel.clone();
        app.handle_event(fold(crate::graph::Fold::Unfolded));
        assert!(first.is_cancelled());
        assert!(app.shell.regraph.is_none());
    }))]]);
}

#[test]
fn test_enter_on_a_ref_unfolds_the_merge_hiding_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    let feat1 = git(&path, &["rev-parse", "feat"]).trim().to_string();
    let mut harness = Harness::new(&path, launch());
    let shown = |count: usize, folded: usize| {
        check(move |app| {
            let View::List(view) = &app.view else {
                panic!("no commit list")
            };
            assert_eq!(view.as_list_state().position().1, count);
            assert_eq!(app.shell.folded_merges.len(), folded);
        })
    };
    harness.run(vec![
        // feat1 goes with the merge folded, though feat points at it
        keys("h"),
        shown(3, 1),
        // feat, first in the sidebar, leaves the merge folded
        keys("1 g"),
        check(|app| {
            assert_eq!(
                app.shell.sidebar.selected_git_name().as_deref(),
                Some("refs/heads/feat")
            )
        }),
        shown(3, 1),
        // enter unfolds it and selects feat1 once the graph is drawn again
        keys("enter"),
        shown(4, 0),
        check(move |app| {
            let View::List(view) = &app.view else {
                panic!("no commit list")
            };
            assert_eq!(view.as_list_state().selected_commit_hash().as_str(), feat1);
        }),
    ]);
}

#[test]
fn test_fold_merge_with_branch_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    git(&path, &["branch", "-q", "-d", "feat"]);
    let mut harness = Harness::new(&path, launch());
    let shown = |count: usize, note: Option<&'static str>| {
        check(move |app| {
            let View::List(view) = &app.view else {
                panic!("no commit list")
            };
            assert_eq!(view.as_list_state().position().1, count);
            assert_eq!(graph_note(app).as_deref(), note);
        })
    };
    harness.run(vec![
        keys("h"),
        shown(3, None),
        // the merge stays folded in the history of the branch, and back in all of it
        keys("shift-l"),
        shown(3, Some("master only")),
        keys("l"),
        shown(4, Some("master only")),
        keys("h"),
        shown(3, Some("master only")),
        keys("shift-l"),
        shown(3, None),
        check(|app| assert_eq!(app.shell.folded_merges.len(), 1)),
    ]);
    // the branch only view loads the repository again, folding draws the graph again only
    assert_eq!(harness.loads.get(), 3);
}

#[test]
fn test_blame_and_timeline_open_once_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let head = git(&path, &["rev-parse", "HEAD"]).trim().to_string();
    let mut harness = Harness::new(&path, launch());
    let open = |event: AppEvent| {
        vec![Step::Act(Box::new(move |app: &mut App| {
            app.handle_event(event);
            // the history loads on another thread: no window yet, and nothing said in the status
            // line while it is quick, see `shows_loading`
            assert!(app.shell.overlay.is_none());
            assert!(matches!(app.shell.app_status.status_line, StatusLine::None));
            assert_eq!(app.background_activity(), None);
        }))]
    };
    let opened = |name: &'static str| {
        let cleared = check(|app| {
            assert!(matches!(app.shell.app_status.status_line, StatusLine::None));
        });
        [overlay(name), cleared]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
    };
    let commit = CommitHash::from(head.as_str());
    harness.run(vec![
        open(AppEvent::OpenBlame {
            commit: commit.clone(),
            path: "f.txt".into(),
            line: None,
        }),
        opened("blame"),
        keys("esc esc"),
        open(AppEvent::OpenTimeline {
            commit,
            path: "f.txt".into(),
        }),
        opened("timeline"),
        keys("esc"),
        // a file with no history says so once loaded, opening nothing
        open(AppEvent::OpenTimeline {
            commit: CommitHash::from(head.as_str()),
            path: "nothing.txt".into(),
        }),
        overlay("none"),
        check(|app| assert_notice(app, "nothing.txt has no history")),
    ]);
}

// Moving in the commit list, the details of the commit before stay shown until those of the one
// selected load, the title saying so once that takes long.
#[test]
fn test_details_stay_while_the_next_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let tips =
        ["master", "feat"].map(|branch| git(&path, &["rev-parse", branch]).trim().to_string());
    // the tips whose full hash is on the screen, as the info shows it
    fn shown(tips: &[String], screen: &str) -> Vec<String> {
        tips.iter()
            .filter(|hash| screen.contains(hash.as_str()))
            .cloned()
            .collect()
    }
    let after = tips.clone();
    let draw_now = |app: &mut App| -> String {
        let backend = ratatui::backend::TestBackend::new(SIZE.0, SIZE.1);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let keys = app.keys_popup_keys();
        let frame = terminal.draw(|f| app.render(f, &keys)).unwrap();
        let rows = frame.buffer.content.chunks(SIZE.0 as usize);
        rows.map(|r| r.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // the info of the first tip, its full hash
        keys("3 2"),
        vec![Step::Act(Box::new(move |app: &mut App| {
            let before = shown(&tips, &draw_now(app));
            assert_eq!(before.len(), 1, "one commit's details");
            app.handle_event(AppEvent::Key(parse_key_event("j").unwrap()));
            app.prepare_render(Rect::new(0, 0, SIZE.0, SIZE.1));
            // loaded already on a fast machine, nothing to see in between
            if !app.is_loading() {
                return;
            }
            let screen = draw_now(app);
            assert_eq!(shown(&tips, &screen), before);
            // no note while it is quick, see `shows_loading`
            assert!(!screen.contains("loading…"), "{screen}");
        }))],
        // once loaded, the other tip's
        screen(move |screen| {
            assert!(!screen.contains("loading…"));
            assert_eq!(shown(&after, screen).len(), 1);
        }),
    ]);
}

// Moving to another file of the local changes, the diff before stays shown until the file's
// loads, the title saying so once that takes long.
#[test]
fn test_local_changes_diff_stays_while_the_next_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("g.txt"), "g\n").unwrap();
    git(&path, &["add", "g.txt"]);
    git(&path, &["commit", "-q", "-m", "g"]);
    std::fs::write(path.join("f.txt"), "FFFF\n").unwrap();
    std::fs::write(path.join("g.txt"), "GGGG\n").unwrap();
    let draw_now = |app: &mut App| -> String {
        let backend = ratatui::backend::TestBackend::new(SIZE.0, SIZE.1);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let keys = app.keys_popup_keys();
        let frame = terminal.draw(|f| app.render(f, &keys)).unwrap();
        let rows = frame.buffer.content.chunks(SIZE.0 as usize);
        rows.map(|r| r.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        // the diff of all the files, then of f.txt alone
        check(|app| assert_eq!(local_change_path(app), Some(":/".into()))),
        vec![Step::Act(Box::new(move |app: &mut App| {
            let screen = draw_now(app);
            assert!(
                screen.contains("FFFF") && screen.contains("GGGG"),
                "{screen}"
            );
            app.handle_event(AppEvent::Key(parse_key_event("j").unwrap()));
            app.prepare_render(Rect::new(0, 0, SIZE.0, SIZE.1));
            // loaded already on a fast machine, nothing to see in between
            if !app.is_loading() {
                return;
            }
            let screen = draw_now(app);
            // no note while it is quick, see `shows_loading`
            assert!(
                screen.contains("GGGG") && !screen.contains("loading…"),
                "{screen}"
            );
        }))],
        screen(|screen| {
            assert!(
                screen.contains("FFFF") && !screen.contains("GGGG"),
                "{screen}"
            );
            assert!(!screen.contains("loading…"));
        }),
    ]);
}

#[test]
fn test_blame_shows_a_commit_on_the_graph_and_checks_one_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let c1 = git(&path, &["rev-parse", "master~1"]).trim().to_string();
    let mut harness = Harness::new(&path, launch());
    let selected = move |subject: &'static str| {
        check(move |app| {
            let View::Detail(view) = &app.view else {
                panic!("no details")
            };
            let commit = view.as_list_state().selected_commit_hash();
            assert_eq!(app.repository.commit(commit).unwrap().subject, subject);
        })
    };
    harness.run(vec![
        // f.txt in the files of c2, the latest commit
        keys("3 [ shift-b"),
        overlay("blame"),
        // the commit of its first line, c1, on the graph, the details still open
        keys("enter"),
        overlay("none"),
        selected("c1"),
        // checking out the commit shown, c1 again, closes the blame once confirmed
        keys("k 3 [ shift-b ["),
        keys("1 space"),
        overlay("blame"),
        keys("enter"),
        overlay("none"),
        check(move |app| assert_eq!(app.repository.head_commit().unwrap().as_str(), c1)),
    ]);
}

#[test]
fn test_keys_finishing_a_sequence_popped_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let popup = |expected: &'static [(&'static str, &'static str)]| {
        check(move |app| {
            let shown: Vec<(String, String)> = app
                .keys_popup_keys()
                .into_iter()
                .map(|k| (k.keys, k.action))
                .collect();
            let expected: Vec<(String, String)> = expected
                .iter()
                .map(|(k, a)| (k.to_string(), a.to_string()))
                .collect();
            assert_eq!(shown, expected);
        })
    };
    harness.run(vec![
        // y on the commit list: what copying can go on with, the keys popup hidden
        popup(&[]),
        keys("y"),
        popup(&[
            ("f", "copy full hash"),
            ("l", "copy link"),
            ("y", "copy hash"),
        ]),
        keys("esc"),
        popup(&[]),
        // the keys popup names them as typed there
        keys("shift-h"),
        check(|app| {
            let keys = app.keys_popup_keys();
            let copy = keys.iter().find(|k| k.action == "copy hash").unwrap();
            assert_eq!(copy.keys, "yy");
        }),
        keys("shift-h"),
        // m with no operation in progress starts nothing on the local changes page
        keys("tab m"),
        check(|app| assert!(app.shell.app_status.pending_keys.is_empty())),
        popup(&[]),
    ]);
}

#[test]
fn test_keys_list_runs_the_action() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // checking out has no key but space; filtered, run from the list, it asks to confirm
        keys("? /"),
        typing("Check out the branch"),
        keys("enter enter"),
        overlay("none"),
        check(|app| assert!(app.shell.dialog.is_some())),
        keys("esc"),
        // on another panel's action, enter does nothing
        keys("? /"),
        typing("Stash all changes"),
        keys("enter enter"),
        overlay("help"),
        check(|app| assert!(app.shell.dialog.is_none())),
    ]);
}

#[test]
fn test_keys_popup_over_the_blame_and_the_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let popup_has = |keys: &'static [&'static str]| {
        check(move |app| {
            let shown: Vec<String> = app
                .keys_popup_keys()
                .into_iter()
                .map(|k| k.action)
                .collect();
            for key in keys {
                assert!(shown.iter().any(|d| d == key), "no {key:?} in {shown:?}");
            }
            // the moving keys work alike everywhere, see `register_moving_keys`
            assert!(!shown.iter().any(|d| d == "move"), "{shown:?}");
        })
    };
    harness.run(vec![
        keys("3 [ shift-b shift-h"),
        popup_has(&[
            "older/newer commit",
            "show on graph",
            "checkout",
            "search",
            "back",
        ]),
        keys("esc esc shift-t"),
        popup_has(&["into the diff", "copy hash"]),
        // typing a search, the popup gives way
        keys("/"),
        popup_has(&[]),
        check(|app| assert!(app.keys_popup_keys().is_empty())),
        // over the command log, not the keys list, which lists them itself
        keys("esc esc ? /"),
        typing("git commands run"),
        keys("enter enter"),
        popup_has(&["copy", "close"]),
        keys("esc ?"),
        check(|app| assert!(app.keys_popup_keys().is_empty())),
    ]);
}

#[test]
fn test_search_options_toggled_in_any_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    // toggled or not from the config's
    let options = |smart_case: bool, fuzzy: bool| {
        check(move |app| {
            let options = app.ctx.search_options.get();
            let config = &app.ctx.core_config.search;
            let toggled = (
                options.smart_case != config.smart_case,
                options.fuzzy != config.fuzzy,
            );
            assert_eq!(toggled, (smart_case, fuzzy));
            // the commit list searches with them too
            let View::Detail(view) = &app.view else {
                panic!("no details")
            };
            assert_eq!(view.as_list_state().search_options(), options);
        })
    };
    harness.run(vec![
        // in the files tree, both
        keys("3 [ / ctrl-g ctrl-x"),
        options(true, true),
        // in the preview, searched as text, only smart case
        keys("esc enter / ctrl-g ctrl-x"),
        options(false, true),
    ]);
}

#[test]
fn test_keys_over_everything_work_over_the_blame_and_the_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("3 [ shift-b l"),
        vec![Step::Event(Box::new(AppEvent::NotifyWarn("warned".into())))],
        check(|app| assert_notice(app, "warned")),
        // dismissed, and the long lines wrapped, without closing the blame
        keys(", w"),
        overlay("blame"),
        check(|app| {
            assert!(notices(app).is_empty());
            assert!(app.ctx.wrap.get());
        }),
        // the commits resized, the focus moved up to the commit shown, like on the pages
        draw(),
        keys("alt-right"),
        check(|app| assert_ne!(app.ctx.layout.borrow().size(Panel::BlameCommits, 0), 0)),
        keys("ctrl-up shift-h"),
        check(|app| {
            let shown: Vec<String> = app
                .keys_popup_keys()
                .into_iter()
                .map(|k| k.action)
                .collect();
            assert!(shown.iter().any(|d| d == "to the lines"), "{shown:?}");
        }),
        // and in the timeline, into the diff
        keys("shift-h esc shift-t"),
        draw(),
        keys("alt-left ctrl-right shift-h"),
        overlay("timeline"),
        check(|app| {
            assert_ne!(app.ctx.layout.borrow().size(Panel::TimelineCommits, 0), 0);
            let shown: Vec<String> = app
                .keys_popup_keys()
                .into_iter()
                .map(|k| k.action)
                .collect();
            assert!(shown.iter().any(|d| d == "select lines"), "{shown:?}");
        }),
    ]);
}

#[test]
fn test_esc_clears_the_picks_before_the_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let state = |picked: usize, searched: bool| {
        check(move |app| {
            let state = app.view.as_list_state().unwrap();
            let shown = (state.picked_commit_hashes().len(), state.search_applied());
            assert_eq!(shown, (picked, searched));
        })
    };
    harness.run(vec![
        keys("v /"),
        typing("c"),
        keys("enter"),
        state(1, true),
        keys("esc"),
        state(0, true),
        keys("esc"),
        state(0, false),
    ]);
}

// The branch only graph is left last: after the search being typed, the picks and the search.
#[test]
fn test_esc_shows_all_commits_after_the_picks_and_the_search() {
    use crate::keybind::UserEvent::Cancel;
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let state = |picked: usize, searched: bool, note: Option<&'static str>| {
        check(move |app| {
            let state = app.view.as_list_state().unwrap();
            let shown = (state.picked_commit_hashes().len(), state.search_applied());
            assert_eq!(shown, (picked, searched));
            assert_eq!(graph_note(app).as_deref(), note);
        })
    };
    let esc_means = |short: Option<&'static str>| {
        check(move |app| assert_eq!(app.view.keys().describe(Cancel), short))
    };
    harness.run(vec![
        keys("shift-l v /"),
        typing("c"),
        keys("esc"),
        check(|app| assert!(!app.is_typing())),
        state(1, false, Some("master only")),
        keys("/"),
        typing("c"),
        keys("enter"),
        state(1, true, Some("master only")),
        keys("esc"),
        state(0, true, Some("master only")),
        esc_means(Some("clear search")),
        keys("esc"),
        state(0, false, Some("master only")),
        esc_means(Some("show all")),
        keys("esc"),
        state(0, false, None),
        esc_means(None),
    ]);
}

// With the commit list focused over the details or a diff of picked commits, L and Esc show all
// the commits again; the diff stays, Esc closing it next.
#[test]
fn test_branch_only_ends_from_the_list_over_the_details() {
    use crate::keybind::UserEvent::Cancel;
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let state = |detail: bool, note: Option<&'static str>, diff: bool| {
        check(move |app| {
            assert_eq!(matches!(app.view, View::Detail(_)), detail);
            assert_eq!(graph_note(app).as_deref(), note);
            assert_eq!(compared(app).is_some(), diff);
        })
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("shift-l enter 2"),
        check(|app| assert_eq!(app.view.keys().describe(Cancel), Some("show all"))),
        keys("esc"),
        state(true, None, false),
        keys("shift-l"),
        state(true, Some("master only"), false),
    ]);
    for end in ["shift-l", "esc"] {
        let mut harness = Harness::new(&path, launch());
        harness.run(vec![
            keys("shift-l v j v shift-d 2"),
            state(true, Some("master only"), true),
            check(|app| assert_eq!(app.view.keys().describe(Cancel), Some("show all"))),
            keys(end),
            state(true, None, true),
            check(|app| {
                assert_eq!(
                    app.view
                        .as_list_state()
                        .unwrap()
                        .picked_commit_hashes()
                        .len(),
                    2
                )
            }),
            // showing a branch's only stays refused, it could hide the picked commits
            keys("shift-l"),
            check(|app| assert_notice(app, "A diff is open, close it first (esc)")),
            keys("esc"),
            state(false, None, false),
        ]);
    }
}

// The commit list beside the details clears the picks first too: it used to clear the search,
// its hint saying it cleared the picks.
#[test]
fn test_esc_clears_the_picks_before_the_search_beside_the_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let state = |picked: usize, searched: bool| {
        check(move |app| {
            assert!(matches!(app.view, View::Detail(_)));
            let state = app.view.as_list_state().unwrap();
            let shown = (state.picked_commit_hashes().len(), state.search_applied());
            assert_eq!(shown, (picked, searched));
        })
    };
    harness.run(vec![
        keys("v /"),
        typing("c"),
        keys("enter v enter 2"),
        state(1, true),
        keys("esc"),
        state(0, true),
        keys("esc"),
        state(0, false),
    ]);
}

// The subject of the commit selected in the commit list.
fn selected_subject(app: &App) -> String {
    let hash = app.view.as_list_state().unwrap().selected_commit_hash();
    app.repository.commit(hash).unwrap().subject.clone()
}

fn commits_picked(count: usize) -> Vec<Step> {
    check(move |app| {
        let state = app.view.as_list_state().unwrap();
        assert_eq!(state.picked_commit_hashes().len(), count);
    })
}

// The command of the popup open.
fn popup_command(app: &App) -> String {
    let popup = app.shell.dialog.as_ref().expect("no popup");
    popup.dialog.command().unwrap().unwrap().commands[0].to_string()
}

#[test]
fn test_click_on_a_commit_opens_its_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("1"),
        mouse_on("c1", TestGesture::Click),
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
        check(|app| assert!(!app.shell.sidebar_focused())),
        check(|app| assert_eq!(selected_subject(app), "c1")),
    ]);
}

#[test]
fn test_double_click_on_a_commit_checks_it_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // the first click opens the details, the second acts on what is drawn there then
        double_click("feat1"),
        check(|app| assert_eq!(selected_subject(app), "feat1")),
        check(|app| assert_eq!(popup_command(app), "checkout feat")),
    ]);
}

#[test]
fn test_ctrl_click_toggles_one_pick() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        mouse_on("c1", TestGesture::CtrlClick),
        commits_picked(1),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        mouse_on("c1", TestGesture::CtrlClick),
        commits_picked(0),
    ]);
}

#[test]
fn test_drag_picks_the_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // on through the sidebar, which picks nothing more
        mouse_on("c2", TestGesture::Drag(&["c1", "Branches"])),
        commits_picked(3),
        check(|app| assert!(!app.view.as_list_state().unwrap().is_visual())),
        check(|app| assert!(app.shell.sidebar.picked().is_empty())),
        check(|app| assert!(matches!(app.view, View::List(_)))),
    ]);
}

#[test]
fn test_double_click_on_an_unpicked_row_clears_the_picks() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("v v"),
        commits_picked(1),
        double_click("c1"),
        commits_picked(0),
        check(|app| assert!(popup_command(app).starts_with("checkout"))),
    ]);
}

// The spinner turning while git runs, or the checks every few seconds finding nothing changed,
// keep a click on what the last frame showed; they used to drop it.
#[test]
fn test_click_after_a_tick() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        vec![
            Step::Locate("c1", (0, 0)),
            // handled before the next frame
            Step::Together(vec![
                Step::Event(Box::new(AppEvent::SpinnerTick)),
                Step::Tick,
                Step::Mouse(TestGesture::Click),
            ]),
        ],
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
        check(|app| assert_eq!(selected_subject(app), "c1")),
    ]);
}

// A double click on a button or menu entry closing it runs nothing on the row under it then.
#[test]
fn test_double_click_on_a_button_acts_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // rows under the buttons
    for n in 0..40 {
        git(
            &path,
            &["commit", "-q", "--allow-empty", "-m", &format!("e{n}")],
        );
    }
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("space"),
        double_click("[Cancel]"),
        check(|app| assert!(app.shell.dialog.is_none())),
        keys("enter"),
        double_click("[x]"),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        check(|app| assert!(app.shell.dialog.is_none())),
        mouse_on("e38", TestGesture::RightClick),
        double_click("Details"),
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
        check(|app| assert!(app.shell.dialog.is_none())),
    ]);
}

#[test]
fn test_clicks_in_the_sidebar() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // a branch: the graph at its commit, as enter, the sidebar keeping the focus
        mouse_on("feat", TestGesture::Click),
        check(|app| {
            let feat = RefSelection::Ref(NamedRef::Branch("feat".into()));
            assert_eq!(app.shell.sidebar.selection(), feat);
            assert!(app.shell.sidebar_focused());
            assert_eq!(selected_subject(app), "feat1");
        }),
        double_click("feat"),
        check(|app| assert_eq!(popup_command(app), "checkout feat")),
        keys("esc"),
        // the icon of another tab shows it, the sidebar keeping the focus
        mouse_on("\u{f04f9}", TestGesture::Click),
        check(|app| assert!(app.shell.sidebar_focused())),
        check(|app| {
            let tags = RefSelection::Section(crate::widget::ref_list::RefSection::Tags);
            assert_eq!(app.shell.sidebar.selection(), tags);
        }),
    ]);
}

#[test]
fn test_click_while_typing_only_dismisses() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("/"),
        typing("c"),
        mouse_on("c1", TestGesture::Click),
        check(|app| assert!(!app.is_typing())),
        check(|app| assert!(!app.view.as_list_state().unwrap().search_applied())),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        // the next click acts, a click and not the second of a double click
        mouse_on("c1", TestGesture::Click),
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
        check(|app| assert!(app.shell.dialog.is_none())),
    ]);
}

#[test]
fn test_click_with_a_popup_open_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("space"),
        check(|app| assert!(app.shell.dialog.is_some())),
        mouse_on("c1", TestGesture::Click),
        mouse_on("c1", TestGesture::RightClick),
        mouse_on("c1", TestGesture::WheelDown),
        check(|app| assert!(app.shell.dialog.is_some())),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        check(|app| assert_eq!(selected_subject(app), "c2")),
    ]);
}

fn popup<'a>(app: &'a App) -> &'a GitDialog {
    &app.shell.dialog.as_ref().expect("a popup").dialog
}

// [Cancel] and [Confirm] on the border of a popup close it or run it, Confirm only once it can
// run: dimmed before, a click on it does nothing.
#[test]
fn test_popup_buttons() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let branch = |name: &'static str| {
        move |path: &Path| git(path, &["branch", "--list", name]).contains(name)
    };
    harness.run(vec![
        keys("b"),
        check(|app| assert!(popup(app).is_editing())),
        check(|app| assert!(!popup(app).can_run())),
        // without a name: typing stops, the popup stays
        mouse_on("[Confirm]", TestGesture::Click),
        check(|app| assert!(!popup(app).is_editing())),
        check(|app| assert!(notices(app).is_empty(), "{:?}", notices(app))),
        mouse_on("Name", TestGesture::Click),
        check(|app| assert!(popup(app).is_editing())),
        typing("x1"),
        check(|app| assert!(popup(app).can_run())),
        mouse_on("[Confirm]", TestGesture::Click),
        check(|app| assert!(app.shell.dialog.is_none())),
        wait_for(branch("x1")),
        keys("b"),
        typing("x2"),
        mouse_on("[Cancel]", TestGesture::Click),
        check(|app| assert!(app.shell.dialog.is_none())),
        check(move |_| assert!(!branch("x2")(&path))),
    ]);
}

// A click on a chevron of a choice goes to the next or previous option, quick clicks too.
#[test]
fn test_popup_chevrons_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let shows = |text: &'static str| screen(move |s| assert!(s.contains(text), "{s}"));
    harness.run(vec![
        keys("shift-u"),
        shows("Mixed: keep"),
        mouse_on("›", TestGesture::Click),
        shows("Soft: keep"),
        mouse_on("‹", TestGesture::Click),
        draw(),
        vec![Step::Mouse(TestGesture::Click)],
        shows("Hard: discard"),
        check(|app| assert!(app.shell.dialog.is_some())),
    ]);
}

// A click on a field selects it: a checkbox toggles, a text field is typed in where clicked.
#[test]
fn test_popup_click_on_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let shows = |text: &'static str| screen(move |s| assert!(s.contains(text), "{s}"));
    harness.run(vec![
        keys("b"),
        typing("abcd"),
        shows("[•] Check it out"),
        // while typing, a click on another field acts at once
        mouse_on("Check it out", TestGesture::Click),
        check(|app| assert!(!popup(app).is_editing())),
        shows("[ ] Check it out"),
        mouse_at("abcd", (2, 0), TestGesture::Click),
        check(|app| assert!(popup(app).is_editing())),
        typing("X"),
        shows("abXcd"),
        // in the text being typed, a click moves the caret
        mouse_at("abXcd", (0, 0), TestGesture::Click),
        typing("Y"),
        shows("YabXcd"),
    ]);
}

fn menu_events(app: &App) -> Vec<UserEvent> {
    let menu = app.shell.menu.as_ref().expect("a menu");
    // past the rules between the sections
    (0..usize::from(u16::MAX))
        .filter_map(|row| menu.event(row))
        .collect()
}

// The menu of a branch in the sidebar fetches and pushes it, pulls into the checked-out one only;
// a remote branch or a remote fetches its remote. Each opens its popup set to them.
#[test]
fn test_sidebar_menu_fetch_pull_push() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let mut harness = Harness::new(&path, launch());
    let has = |events: &'static [UserEvent], not: &'static [UserEvent]| {
        check(move |app| {
            let menu = menu_events(app);
            assert!(events.iter().all(|e| menu.contains(e)), "{menu:?}");
            assert!(!not.iter().any(|e| menu.contains(e)), "{menu:?}");
        })
    };
    use UserEvent::{Fetch, Pull, Push};
    harness.run(vec![
        // feat, then master, checked out
        mouse_at("Branches", (0, 1), TestGesture::RightClick),
        has(&[Fetch, Push], &[Pull]),
        keys("esc"),
        mouse_at("Branches", (0, 2), TestGesture::RightClick),
        has(&[Fetch, Pull, Push], &[]),
        keys("esc"),
        // nothing works in a tab without rows
        mouse_on("\u{f04f9}", TestGesture::RightClick),
        check(|app| assert!(app.shell.menu.is_none())),
        keys("[ ["),
        // pushing feat from its menu
        mouse_at("Branches", (0, 1), TestGesture::RightClick),
        mouse_on("Push", TestGesture::Click),
        draw(),
        screen(|s| assert!(s.contains("‹ feat ›"), "{s}")),
        keys("esc"),
        mouse_on("\u{f015f}", TestGesture::Click),
        mouse_on("origin", TestGesture::RightClick),
        has(&[Fetch], &[Pull, Push]),
    ]);
}

fn menu_has(on: &'static [UserEvent], off: &'static [UserEvent]) -> Vec<Step> {
    check(move |app| {
        let menu = menu_events(app);
        assert!(
            on.iter().all(|e| menu.contains(e)),
            "{menu:?} lacks one of {on:?}"
        );
        assert!(
            !off.iter().any(|e| menu.contains(e)),
            "{menu:?} has one of {off:?}"
        );
    })
}

// The menu of a commit lists the commands that work on it: none moving to the commit checked
// out, none rewriting a commit off its history or picking one on it; on a stash, applying it,
// diffing and copying only. Moving about, picking and searching are left to the keys.
#[test]
fn test_menu_on_commits_lists_what_works() {
    use UserEvent::*;
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("s.txt"), "s\n").unwrap();
    git(&path, &["add", "s.txt"]);
    git(&path, &["stash", "-q", "-m", "stashed"]);
    let mut harness = Harness::new(&path, launch());
    let moves = &[Cancel, Search, ToggleSelect];
    harness.run(vec![
        mouse_on("c2", TestGesture::RightClick),
        menu_has(
            &[Squash, DropCommit, AmendCommit, Revert, Reset],
            &[Checkout, Merge, Rebase, CherryPick],
        ),
        menu_has(&[], moves),
        keys("esc"),
        mouse_on("feat1", TestGesture::RightClick),
        menu_has(
            &[Checkout, Merge, Rebase, CherryPick, Reset],
            &[Squash, DropCommit, AmendCommit, Revert],
        ),
        keys("esc"),
        mouse_on("stashed", TestGesture::RightClick),
        menu_has(
            &[Select, Diff, Confirm, ShortCopy],
            &[
                Merge,
                Rebase,
                CherryPick,
                Squash,
                CreateBranch,
                CreateTag,
                ActiveBranchOnly,
                Reset,
                OpenInBrowser,
                CopyLink,
            ],
        ),
        keys("esc"),
        // the keys say so, unlisted
        mouse_on("feat1", TestGesture::Click),
        keys("esc"),
        keys("s"),
        check(|app| assert_notice(app, "not on master")),
    ]);
}

// The menu of the checked-out branch in the sidebar has no checkout, merge, rebase or delete; a
// ref's commands follow its commit, and this branch only is on branches alone, active branch only on
// no row.
#[test]
fn test_sidebar_menu_lists_what_works() {
    use UserEvent::*;
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["tag", "v1", "HEAD~1"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // feat, then master
        mouse_at("Branches", (0, 1), TestGesture::RightClick),
        // the commands on a commit are the commit list's, no ref's
        menu_has(
            &[Checkout, Merge, Rebase, DeleteRef, ThisBranchOnly],
            &[
                CherryPick,
                Squash,
                AmendCommit,
                DropCommit,
                Revert,
                Reset,
                ActiveBranchOnly,
            ],
        ),
        keys("esc"),
        mouse_at("Branches", (0, 2), TestGesture::RightClick),
        menu_has(
            &[ThisBranchOnly],
            &[Checkout, Merge, Rebase, DeleteRef, Squash, Revert, Reset],
        ),
        keys("esc"),
        // nor their keys
        keys("u"),
        keys("U"),
        keys("A"),
        keys("C"),
        check(|app| assert!(app.shell.dialog.is_none())),
        mouse_on("\u{f04f9}", TestGesture::Click),
        mouse_at("Tags", (0, 1), TestGesture::RightClick),
        menu_has(
            &[Checkout],
            &[ActiveBranchOnly, ThisBranchOnly, CherryPick, Revert, Reset],
        ),
    ]);
}

// From the menu of a commit, this branch only (bound to no key) shows the branch at it, or all
// again: listed on a commit with one branch, saying so with several. Branch only does what L does.
#[test]
fn test_menu_branch_only_of_the_commit() {
    use crate::keybind::UserEvent::{ActiveBranchOnly, ThisBranchOnly};
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let filter = |expected: GraphFilter| {
        check(move |app| {
            assert_eq!(
                format!("{:?}", app.shell.graph_filter),
                format!("{expected:?}")
            )
        })
    };
    let run = |row: &'static str, entry: &'static str| {
        let mut steps = mouse_on(row, TestGesture::RightClick);
        steps.extend(mouse_on(entry, TestGesture::Click));
        steps.extend(draw());
        steps
    };
    let feat = || GraphFilter::BranchOnly(Some(NamedRef::Branch("feat".into())));
    harness.run(vec![
        mouse_on("feat1", TestGesture::RightClick),
        menu_has(&[ActiveBranchOnly, ThisBranchOnly], &[]),
        // no key shown for it
        screen(|s| {
            let after = s.split("This branch only").nth(1).unwrap();
            assert!(after.trim_start().starts_with('│'), "{s}");
        }),
        keys("esc"),
        run("feat1", "This branch only"),
        filter(feat()),
        run("feat1", "This branch only"),
        filter(GraphFilter::All),
        // as L: the current branch's
        run("feat1", "Active branch only"),
        filter(GraphFilter::BranchOnly(None)),
        keys("shift-l"),
        filter(GraphFilter::All),
        // no branch at c1
        mouse_on("c1", TestGesture::RightClick),
        menu_has(&[ActiveBranchOnly], &[ThisBranchOnly]),
        keys("esc"),
        // two at c2, to choose in the sidebar
        outside_git(&["branch", "other"]),
        keys("ctrl-r"),
        draw(),
        mouse_on("c2", TestGesture::RightClick),
        menu_has(&[ActiveBranchOnly], &[ThisBranchOnly]),
        keys("esc"),
        vec![Step::Act(Box::new(|app| app.run_event(ThisBranchOnly)))],
        filter(GraphFilter::All),
        check(|app| assert_notice(app, "sidebar")),
    ]);
}

// Branch only of a remote branch: from the menu of a commit with only it, or of its row in the
// sidebar; the [x] on the commits shows all of them again.
#[test]
fn test_branch_only_of_a_remote_branch() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    // feat on origin only
    git(&path, &["branch", "-q", "-D", "feat"]);
    let mut harness = Harness::new(&path, launch());
    let filter = |expected: &'static str| {
        check(move |app| assert_eq!(format!("{:?}", app.shell.graph_filter), expected))
    };
    let remote_feat = "BranchOnly(Some(RemoteBranch(\"origin/feat\")))";
    harness.run(vec![
        mouse_on("feat1", TestGesture::RightClick),
        mouse_on("This branch only", TestGesture::Click),
        draw(),
        filter(remote_feat),
        screen(|s| assert!(s.contains("origin/feat only"), "{s}")),
        mouse_on("[x]", TestGesture::Click),
        filter("All"),
        // the tab of the remotes by its icon, origin, origin/feat first under it
        mouse_on("\u{f015f}", TestGesture::Click),
        mouse_at("Remotes", (0, 1), TestGesture::Click),
        mouse_at("Remotes", (0, 2), TestGesture::RightClick),
        check(|app| {
            let feat = RefSelection::Ref(NamedRef::RemoteBranch("origin/feat".into()));
            assert_eq!(app.shell.sidebar.selection(), feat);
        }),
        menu_has(&[UserEvent::ThisBranchOnly], &[UserEvent::ActiveBranchOnly]),
        mouse_on("This branch only", TestGesture::Click),
        filter(remote_feat),
    ]);
}

// The menus of the local changes leave out the page's commands and the diff's context.
#[test]
fn test_local_changes_menus_leave_out_the_page_commands() {
    use UserEvent::*;
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    let page = &[
        Commit,
        ToggleAmend,
        Abort,
        Continue,
        Cancel,
        Search,
        ToggleSelect,
    ];
    harness.run(vec![
        mouse_on("b.txt", TestGesture::RightClick),
        menu_has(&[Select, Discard], page),
        keys("esc"),
        mouse_on("f.txt", TestGesture::Click),
        draw(),
        mouse_on("changed", TestGesture::RightClick),
        menu_has(
            &[Select],
            &[IncreaseDiffContext, DecreaseDiffContext, NavigateLeft],
        ),
        menu_has(&[], page),
    ]);
}

// In the diffs too, y starts copying: y the hunk or lines, f the file's absolute path, l the link,
// as in the lists.
#[test]
fn test_copy_keys_alike_in_the_diffs() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    let next = |expected: &'static [(&'static str, &'static str)]| {
        check(move |app| {
            assert_eq!(app.shell.app_status.pending_keys.len(), 1);
            let next: Vec<(String, String)> = app
                .keys_popup_keys()
                .into_iter()
                .map(|k| (k.keys, k.action))
                .collect();
            let expected: Vec<(String, String)> = expected
                .iter()
                .map(|(k, a)| (k.to_string(), a.to_string()))
                .collect();
            assert_eq!(next, expected);
        })
    };
    harness.run(vec![
        // the diff of the commit's file
        keys("enter 3 ] j enter"),
        keys("y"),
        next(&[
            ("f", "copy full path"),
            ("l", "copy link"),
            ("y", "copy hunk"),
        ]),
        keys("esc esc esc esc"),
        // the diff of a local change
        keys("tab"),
        mouse_on("f.txt", TestGesture::Click),
        keys("enter y"),
        // no link: the change isn't on the web host
        next(&[("f", "copy full path"), ("y", "copy hunk")]),
    ]);
}

// [x] at the top right of the details, the keys popup, a window or a popup closes it.
#[test]
fn test_close_buttons() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("enter"),
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
        mouse_on("[x]", TestGesture::Click),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        keys("shift-h"),
        check(|app| assert!(app.shell.keys_popup)),
        mouse_on("[x]", TestGesture::Click),
        check(|app| assert!(!app.shell.keys_popup)),
        keys("?"),
        check(|app| assert!(app.shell.overlay.is_some())),
        mouse_on("[x]", TestGesture::Click),
        check(|app| assert!(app.shell.overlay.is_none())),
        keys("b"),
        mouse_on("[x]", TestGesture::Click),
        check(|app| assert!(app.shell.dialog.is_none())),
    ]);
}

#[test]
fn test_click_below_the_last_row_only_focuses() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("1"),
        mouse_at("c1", (0, 10), TestGesture::Click),
        check(|app| assert!(!app.shell.sidebar_focused())),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        check(|app| assert_eq!(selected_subject(app), "c2")),
    ]);
    // a new repository, no commit to click
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "master"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        mouse_at("Commits", (0, 3), TestGesture::Click),
        mouse_at("Commits", (0, 3), TestGesture::CtrlClick),
        mouse_at("Commits", (0, 3), TestGesture::DragBy(0, 2)),
        check(|app| assert!(matches!(app.view, View::List(_)))),
    ]);
}

#[test]
fn test_border_press_still_resizes() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let width = |app: &App| app.ctx.layout.borrow().size(Panel::Sidebar, 0);
    harness.run(vec![
        // the right border of the sidebar, its corner at the top
        mouse_at("╮", (0, 5), TestGesture::DragBy(6, 0)),
        draw(),
        check(move |app| assert!(width(app) > 0)),
        commits_picked(0),
        check(|app| assert!(!app.shell.sidebar_focused())),
    ]);
}

// A click on a border, or the padding inside it, focuses its panel, a border to drag too; a drag
// only resizes, see `test_border_press_still_resizes`.
#[test]
fn test_click_on_a_border_focuses_its_panel() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        check(|app| assert!(!app.shell.sidebar_focused())),
        // the right border of the sidebar, which drags
        mouse_at("╮", (0, 5), TestGesture::Click),
        check(|app| assert!(app.shell.sidebar_focused())),
        // the title on the commits' top border, then their left padding
        mouse_on("[2] Commits", TestGesture::Click),
        check(|app| assert!(!app.shell.sidebar_focused())),
        keys("1"),
        mouse_at("c1", (-3, 0), TestGesture::Click),
        check(|app| assert!(!app.shell.sidebar_focused())),
        // the commit message's types in it, see `test_click_on_the_message_panel_types_in_it`
        keys("tab"),
        mouse_on("[3] Commit", TestGesture::Click),
        check(|app| assert!(app.is_typing())),
        mouse_on("[1] Unstaged", TestGesture::Click),
        check(|app| assert_ne!(app.panel_keys().describe(UserEvent::Edit), Some("type"))),
        local_scope(Scope::LocalChanges),
    ]);
}

// While a popup or the menu is open, the mouse moves no border: it used to, from the popup's own
// border over one too.
#[test]
fn test_no_border_drag_over_a_popup_or_the_menu() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let width = |app: &App| app.ctx.layout.borrow().size(Panel::Sidebar, 0);
    harness.run(vec![
        keys("space"),
        mouse_at("╮", (0, 5), TestGesture::DragBy(6, 0)),
        draw(),
        check(move |app| assert_eq!(width(app), 0)),
        check(|app| assert!(app.shell.dialog.is_some())),
        keys("esc"),
        mouse_on("c1", TestGesture::RightClick),
        mouse_at("╮", (0, 5), TestGesture::DragBy(6, 0)),
        draw(),
        check(move |app| assert_eq!(width(app), 0)),
    ]);
}

#[test]
fn test_wheel_scrolls_the_panel_under_the_pointer() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let selection = Rc::new(RefCell::new(None));
    let before = selection.clone();
    harness.run(vec![
        keys("1"),
        check(move |app| *before.borrow_mut() = Some(app.shell.sidebar.selection())),
        keys("2"),
        mouse_at("Branches", (0, 1), TestGesture::WheelDown),
        check(|app| assert!(app.shell.sidebar_focused())),
        // the wheel scrolls the rows shown, not the selection
        check(move |app| assert_eq!(Some(app.shell.sidebar.selection()), *selection.borrow())),
        check(|app| assert_eq!(selected_subject(app), "c2")),
    ]);
}

// The wheel scrolls the graph, the selected commit staying even once off the rows shown; moving
// the selection shows it again.
#[test]
fn test_wheel_scrolls_the_graph_not_the_selection() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..60 {
        let message = format!("commit-{i:02}");
        git(&path, &["commit", "-q", "--allow-empty", "-m", &message]);
    }
    let offset = |app: &App| app.view.as_list_state().unwrap().cursor().offset();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        check(|app| assert_eq!(selected_subject(app), "commit-59")),
        mouse_on("commit-50", TestGesture::WheelDown),
        mouse_on("commit-50", TestGesture::WheelDown),
        mouse_on("commit-50", TestGesture::WheelDown),
        check(|app| assert_eq!(selected_subject(app), "commit-59")),
        check(move |app| assert_eq!(offset(app), 3 * WHEEL_ROWS)),
        // drawn again, the rows stay scrolled
        draw(),
        check(move |app| assert_eq!(offset(app), 3 * WHEEL_ROWS)),
        mouse_on("commit-50", TestGesture::WheelUp),
        check(move |app| assert_eq!(offset(app), 2 * WHEEL_ROWS)),
        keys("j"),
        check(|app| assert_eq!(selected_subject(app), "commit-58")),
        check(move |app| assert!(offset(app) <= 1, "{}", offset(app))),
    ]);
}

// Dragging a scrollbar's thumb focuses its panel and scrolls it as the wheel does, the selection
// staying: to the last rows at the bottom of the track, the first at the top.
#[test]
fn test_drag_the_scrollbar_thumb() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..120 {
        let message = format!("commit-{i:03}");
        git(&path, &["commit", "-q", "--allow-empty", "-m", &message]);
    }
    let offset = |app: &App| app.view.as_list_state().unwrap().cursor().offset();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("1"),
        check(move |app| assert_eq!(offset(app), 0)),
        mouse_on("█", TestGesture::DragBy(0, 5)),
        check(|app| assert!(!app.shell.sidebar_focused())),
        check(|app| assert_eq!(selected_subject(app), "commit-119")),
        check(move |app| assert!(offset(app) > 5, "{}", offset(app))),
        draw(),
        // the oldest commit shown
        mouse_on("█", TestGesture::DragBy(0, 100)),
        draw(),
        screen(|s| assert!(s.contains(" c1 "), "{s}")),
        // past the top of the track
        mouse_on("█", TestGesture::DragBy(0, -100)),
        check(move |app| assert_eq!(offset(app), 0)),
        check(|app| assert_eq!(selected_subject(app), "commit-119")),
    ]);
}

#[test]
fn test_click_after_a_reload_uses_the_drawn_frame() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        vec![Step::Locate("c1", (0, 0))],
        // reloaded after the frame: what it showed may have moved
        keys("ctrl-r"),
        vec![Step::Mouse(TestGesture::Click)],
        check(|app| assert!(matches!(app.view, View::List(_)))),
        // drawn again, a click acts
        mouse_on("c1", TestGesture::Click),
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
    ]);
}

// The menu open drawn with `shown` in it, and none of `left_out`; nothing else on the screen
// shows those words, the status bar showing the keys of the menu.
fn menu_shows(shown: &'static [&'static str], left_out: &'static [&'static str]) -> Vec<Step> {
    let mut steps = check(|app| assert!(app.shell.menu.is_some()));
    steps.extend(screen(move |screen| {
        for text in shown {
            assert!(screen.contains(text), "{text:?} not in\n{screen}");
        }
        for text in left_out {
            assert!(!screen.contains(text), "{text:?} in\n{screen}");
        }
    }));
    steps
}

#[test]
fn test_right_click_menu_on_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        mouse_on("c1", TestGesture::RightClick),
        check(|app| assert_eq!(selected_subject(app), "c1")),
        // the keys of the page, not those of the whole app, nor the moves
        menu_shows(&["Checkout", "Merge"], &["Push", "Move"]),
        // the status line lists the keys of the menu, which takes them all
        screen(|screen| {
            let status = screen.lines().last().unwrap();
            assert!(
                status.contains("run") && !status.contains("fetch"),
                "{status}"
            );
        }),
        // a click on an entry runs it, as its key
        mouse_on("Merge", TestGesture::Click),
        check(|app| assert!(app.shell.menu.is_none())),
        check(|app| assert!(popup_command(app).starts_with("merge"))),
        keys("esc"),
        // the keys move in it and run the selected entry
        mouse_on("c1", TestGesture::RightClick),
        keys("j"),
        check(|app| assert_eq!(app.shell.menu.as_ref().unwrap().selected(), 1)),
        keys("esc"),
        check(|app| assert!(app.shell.menu.is_none())),
        check(|app| assert!(app.shell.dialog.is_none())),
        // hovering selects an entry, enter runs it
        mouse_on("c1", TestGesture::RightClick),
        mouse_on("Merge", TestGesture::Hover),
        keys("enter"),
        check(|app| assert!(popup_command(app).starts_with("merge"))),
        keys("esc"),
        // a click outside only closes it
        mouse_on("c1", TestGesture::RightClick),
        mouse_on("c2", TestGesture::Click),
        check(|app| assert!(app.shell.menu.is_none())),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        check(|app| assert_eq!(selected_subject(app), "c1")),
    ]);
}

#[test]
fn test_right_click_on_an_unpicked_row_clears_the_picks() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("v v"),
        commits_picked(1),
        mouse_on("c1", TestGesture::RightClick),
        commits_picked(0),
        check(|app| assert!(app.shell.menu.is_some())),
    ]);
}

#[test]
fn test_right_click_on_a_picked_row_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("v j v"),
        commits_picked(2),
        mouse_on("feat1", TestGesture::RightClick),
        commits_picked(2),
        // c2 and feat1: diffing both, not cherry-picking c2 on master already
        menu_shows(&["Diff"], &["Cherry-pick"]),
    ]);
}

// Where the focus is in the details, on their tab.
fn detail_focus(focus: DetailFocus, tab: DetailTab) -> Vec<Step> {
    check(move |app| {
        let View::Detail(view) = &app.view else {
            panic!("no details");
        };
        assert_eq!((view.focus(), view.tab()), (focus, tab));
    })
}

#[test]
fn test_click_on_a_detail_tab_switches_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // the details opened, the focus staying on the list
        mouse_on("c1", TestGesture::Click),
        detail_focus(DetailFocus::List, DetailTab::Info),
        // the top bar says Local Changes too
        mouse_at("Info", (6, 0), TestGesture::Click),
        detail_focus(DetailFocus::Files, DetailTab::Changes),
        mouse_on("Files", TestGesture::Click),
        detail_focus(DetailFocus::Files, DetailTab::Files),
        mouse_on("Info", TestGesture::Click),
        detail_focus(DetailFocus::Info, DetailTab::Info),
    ]);
}

#[test]
fn test_click_on_a_file_opens_its_diff() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("enter 3 ]"),
        detail_focus(DetailFocus::Files, DetailTab::Changes),
        // its diff beside it, the focus staying on the files, a click on the diff going in
        mouse_on("f.txt", TestGesture::Click),
        detail_focus(DetailFocus::Files, DetailTab::Changes),
        mouse_on("MASTER", TestGesture::Click),
        detail_focus(DetailFocus::Pane, DetailTab::Changes),
        // the preview of the files tab
        keys("]"),
        mouse_on("f.txt", TestGesture::Click),
        detail_focus(DetailFocus::Files, DetailTab::Files),
        // a line of the preview, the focus staying in it
        mouse_on("MASTER", TestGesture::Click),
        detail_focus(DetailFocus::Pane, DetailTab::Files),
    ]);
}

#[test]
fn test_click_in_the_commit_list_over_the_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("enter 3 ]"),
        // that commit's details, the focus staying on the list, unlike enter
        mouse_on("c1", TestGesture::Click),
        check(|app| assert_eq!(selected_subject(app), "c1")),
        detail_focus(DetailFocus::List, DetailTab::Changes),
    ]);
}

#[test]
fn test_double_click_on_a_diff_line_applies_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // on feat, a new file of two lines, which the working tree on master doesn't have
    git(&path, &["checkout", "-q", "feat"]);
    std::fs::write(path.join("h.txt"), "one\ntwo\n").unwrap();
    git(&path, &["add", "h.txt"]);
    git(&path, &["commit", "-q", "-m", "feat2"]);
    git(&path, &["checkout", "-q", "master"]);
    let mut harness = Harness::new(&path, launch());
    let applied = path.join("h.txt");
    harness.run(vec![
        mouse_on("feat2", TestGesture::Click),
        keys("3 ]"),
        // the line clicked, not its hunk
        double_click("two"),
        check(move |_| assert_eq!(std::fs::read_to_string(&applied).unwrap(), "two\n")),
    ]);
}

// A right click on a line not picked clears the picked lines, so its menu acts on that line, as
// on the other lists: in the preview, the blame and the diff of the timeline.
#[test]
fn test_right_click_on_an_unpicked_line_clears_the_picks() {
    use crate::keybind::UserEvent::ShortCopy;
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let copies = |short: &'static str| {
        check(move |app| assert_eq!(app.panel_keys().describe(ShortCopy), Some(short)))
    };
    // the lines MASTER and c of f.txt in c2, picked, then a right click on one of them and on a
    let pick_then_right_click = |open: Vec<Step>, pick: &'static str| {
        let mut steps = open;
        steps.extend(mouse_on("MASTER", TestGesture::Click));
        steps.extend(keys(pick));
        steps.extend(copies("copy lines"));
        steps.extend(mouse_on("MASTER", TestGesture::RightClick));
        steps.extend(keys("esc"));
        steps.extend(copies("copy lines"));
        steps.extend(mouse_at("MASTER", (0, -1), TestGesture::RightClick));
        steps.extend(keys("esc"));
        steps.extend(copies("copy line"));
        // off the lines, on empty space, too
        steps.extend(keys(pick));
        steps.extend(copies("copy lines"));
        steps.extend(mouse_at("MASTER", (0, 6), TestGesture::RightClick));
        steps.extend(keys("esc"));
        steps.extend(copies("copy line"));
        steps
    };
    for (open, pick) in [("enter 3 [ shift-b", "v j v"), ("enter 3 [ shift-t", "v v")] {
        let mut harness = Harness::new(&path, launch());
        harness.run(vec![pick_then_right_click(keys(open), pick)]);
    }
    let mut harness = Harness::new(&path, launch());
    let mut preview = keys("enter 3 [");
    preview.extend(mouse_on("f.txt", TestGesture::Click));
    harness.run(vec![pick_then_right_click(preview, "v j v")]);
}

// A right click off the rows, on empty space or a diff's file header, is on none picked: it clears
// them, in the lists as on a row not picked.
#[test]
fn test_right_click_off_the_rows_clears_the_picks() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = local_changes_harness(dir.path());
    // in the diff of all the changes, with a header of its own
    git(&path, &["add", "-N", "a.txt"]);
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let picks = |shown: bool| screen(move |s| assert_eq!(s.contains("2 picked"), shown, "{s}"));
    let lines = |short: &'static str| {
        check(move |app| assert_eq!(app.panel_keys().describe(UserEvent::ShortCopy), Some(short)))
    };
    harness.run(vec![
        // the files: a.txt and b.txt
        keys("j v j v"),
        picks(true),
        mouse_at("[1] Unstaged", (2, 8), TestGesture::RightClick),
        keys("esc"),
        picks(false),
        // the lines of the diff of all of them, then the header of a file
        keys("g enter enter v j v"),
        lines("copy lines"),
        mouse_on("── f.txt", TestGesture::RightClick),
        keys("esc"),
        lines("copy line"),
        // and empty space under the diff
        keys("v j v"),
        lines("copy lines"),
        mouse_at("[3] Commit", (60, -3), TestGesture::RightClick),
        keys("esc"),
        lines("copy line"),
        // the commits and the refs
        keys("tab 2 v j v"),
        picks(true),
        mouse_at("c1", (0, 3), TestGesture::RightClick),
        keys("esc"),
        picks(false),
        keys("1 g v j v"),
        picks(true),
        mouse_at("Branches", (0, 5), TestGesture::RightClick),
        keys("esc"),
        picks(false),
    ]);
}

// A right click in another panel clears the picks too: anywhere off them. The diff of the commits
// picked stays open.
#[test]
fn test_right_click_in_another_panel_clears_the_picks() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    let picks = |shown: bool| screen(move |s| assert_eq!(s.contains("2 picked"), shown, "{s}"));
    let lines = |short: &'static str| {
        check(move |app| assert_eq!(app.panel_keys().describe(UserEvent::ShortCopy), Some(short)))
    };
    harness.run(vec![
        // the files, then the diff
        keys("j v j v"),
        picks(true),
        mouse_on("1 b", TestGesture::RightClick),
        keys("esc"),
        keys("1"),
        picks(false),
        // the lines of the diff of f.txt, then the commit message
        keys("j"),
        mouse_on("MASTER", TestGesture::Click),
        keys("v k v"),
        lines("copy lines"),
        mouse_on("Summary", TestGesture::RightClick),
        // its menu closed, if any
        vec![Step::Act(Box::new(|app| app.shell.menu = None))],
        // a cell over, no double click
        mouse_at("MASTER", (1, 0), TestGesture::Click),
        lines("copy line"),
        // the commits, then the refs; the refs, then the commits
        keys("tab 2 v j v"),
        picks(true),
        mouse_on("\u{f04f9}", TestGesture::RightClick),
        keys("esc"),
        picks(false),
        keys("1 [ [ g v j v"),
        picks(true),
        mouse_on("c1", TestGesture::RightClick),
        keys("esc"),
        picks(false),
        // the commits of a diff, the diff staying open
        keys("2 g v j v shift-d"),
        picks(true),
        mouse_on("f.txt", TestGesture::RightClick),
        keys("esc"),
        picks(false),
        check(|app| assert!(compared(app).is_some())),
    ]);
}

// A double click on a line not picked acts on it alone, as on the other lists.
#[test]
fn test_double_click_on_an_unpicked_diff_line_clears_the_picks() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["checkout", "-q", "feat"]);
    std::fs::write(path.join("h.txt"), "one\ntwo\nthree\n").unwrap();
    git(&path, &["add", "h.txt"]);
    git(&path, &["commit", "-q", "-m", "feat2"]);
    git(&path, &["checkout", "-q", "master"]);
    let mut harness = Harness::new(&path, launch());
    let applied = path.join("h.txt");
    harness.run(vec![
        mouse_on("feat2", TestGesture::Click),
        keys("3 ]"),
        mouse_on("one", TestGesture::Drag(&["two"])),
        double_click("three"),
        check(move |_| assert_eq!(std::fs::read_to_string(&applied).unwrap(), "three\n")),
    ]);
}

#[test]
fn test_click_on_a_diff_line_selects_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["checkout", "-q", "feat"]);
    std::fs::write(path.join("h.txt"), "one\ntwo\n").unwrap();
    git(&path, &["add", "h.txt"]);
    git(&path, &["commit", "-q", "-m", "feat2"]);
    git(&path, &["checkout", "-q", "master"]);
    let mut harness = Harness::new(&path, launch());
    let applied = path.join("h.txt");
    harness.run(vec![
        mouse_on("feat2", TestGesture::Click),
        keys("3 ]"),
        // into the lines of its hunk, on the line clicked rather than the first
        mouse_on("two", TestGesture::Click),
        keys("space"),
        check(move |_| assert_eq!(std::fs::read_to_string(&applied).unwrap(), "two\n")),
    ]);
}

#[test]
fn test_drag_in_a_hunk_diff_picks_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        mouse_on("feat1", TestGesture::Click),
        keys("3 ]"),
        // from FEAT up to the b it replaces, the diff in its hunks
        mouse_at("FEAT", (0, 0), TestGesture::DragBy(0, -1)),
        detail_focus(DetailFocus::Pane, DetailTab::Changes),
        keys("space"),
        check(|app| assert_notice(app, "The lines doesn't apply")),
    ]);
}

// `repository` with three changed files: a.txt, b.txt and f.txt, on the local changes page; the
// diff's title is the selected row, /, so the files are drawn only in their tree.
fn local_changes_harness(dir: &Path) -> (PathBuf, Harness) {
    let path = repository(dir);
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    std::fs::write(path.join("a.txt"), "a\n").unwrap();
    std::fs::write(path.join("b.txt"), "b\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let harness = Harness::new(&path, launch);
    (path, harness)
}

fn staged(path: &Path) -> String {
    git(path, &["diff", "--cached", "--name-only"])
}

fn local_scope(scope: Scope) -> Vec<Step> {
    check(move |app| assert_eq!(app.current_scope(), scope))
}

#[test]
fn test_double_click_stages_and_unstages_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let (path, mut harness) = local_changes_harness(dir.path());
    let (once, twice) = (path.clone(), path.clone());
    harness.run(vec![
        double_click("f.txt"),
        check(move |_| assert_eq!(staged(&once).trim(), "f.txt")),
        // now in the staged files
        double_click("f.txt"),
        check(move |_| assert_eq!(staged(&twice).trim(), "")),
    ]);
}

#[test]
fn test_click_on_a_changed_file_opens_its_diff() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    harness.run(vec![
        // its diff beside it, the focus staying on the files
        mouse_on("b.txt", TestGesture::Click),
        local_scope(Scope::LocalChanges),
        check(|app| assert_eq!(local_change_path(app).as_deref(), Some("b.txt"))),
    ]);
}

#[test]
fn test_drag_and_ctrl_click_pick_files() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    let picked = |shown: &'static str| {
        screen(move |screen| assert!(screen.contains(shown), "{shown:?} not in\n{screen}"))
    };
    harness.run(vec![
        mouse_on("b.txt", TestGesture::Drag(&["f.txt"])),
        picked("2 picked"),
        local_scope(Scope::LocalChanges),
        mouse_on("b.txt", TestGesture::CtrlClick),
        picked("1 picked"),
        // the same cell: the diff's title is b.txt now
        vec![Step::Mouse(TestGesture::CtrlClick)],
        picked("2 picked"),
    ]);
}

// [Commit] on the border of the commit message commits as the key does, while typing too; with
// nothing to commit it is dimmed and does nothing.
#[test]
fn test_commit_button() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    harness.run(vec![
        mouse_on("[Commit]", TestGesture::Click),
        check(|app| assert!(app.shell.dialog.is_none())),
        check(|app| assert!(!app.is_typing())),
        check(|app| assert!(notices(app).is_empty(), "{:?}", notices(app))),
        double_click("b.txt"),
        mouse_on("Summary", TestGesture::Click),
        typing("msg"),
        mouse_on("[Commit]", TestGesture::Click),
        check(|app| assert!(app.shell.dialog.is_some())),
    ]);
}

// The amend checkbox at the bottom left of the commit message is checked while amending, a click
// toggling it as the key does, while typing too.
#[test]
fn test_amend_checkbox() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    let amending = |on: bool| {
        let mark = if on { "[•] Amend" } else { "[ ] Amend" };
        screen(move |s| assert!(s.contains(mark), "{s}"))
    };
    harness.run(vec![
        draw(),
        amending(false),
        mouse_on("[ ] Amend", TestGesture::Click),
        draw(),
        amending(true),
        // typing the summary, now the last commit's
        mouse_at("[3] Commit", (2, 1), TestGesture::Click),
        check(|app| assert!(app.is_typing())),
        mouse_on("[•] Amend", TestGesture::Click),
        draw(),
        amending(false),
        check(|app| assert!(!app.is_typing())),
    ]);
}

// A click on a box of the commit message types in it; while typing, a click on a box types in the
// box clicked, and a double click keeps typing.
#[test]
fn test_click_on_the_message_box_types_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    harness.run(vec![
        mouse_on("Summary", TestGesture::Click),
        check(|app| assert!(app.is_typing())),
        typing("title"),
        mouse_on("Description", TestGesture::Click),
        check(|app| assert!(app.is_typing())),
        typing("body"),
        double_click("title"),
        check(|app| assert!(app.is_typing())),
        typing("!"),
        check(|app| assert_eq!(draft(app), "!title\n\nbody")),
    ]);
}

// The lines changed show beside each file on both pages, following what is staged, but not where
// the name takes the room.
#[test]
fn test_files_show_the_lines_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let long = format!("{}x.txt", "long".repeat(8));
    std::fs::write(path.join(&long), "a\n").unwrap();
    git(&path, &["add", "."]);
    git(&path, &["commit", "-q", "-m", "long"]);
    std::fs::write(path.join(&long), "b\n").unwrap();
    std::fs::write(path.join("f.txt"), "changed\nmore\n").unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let shows = |file: &'static str, times: usize| {
        screen(move |s| assert_eq!(s.matches(file).count(), times, "{file}\n{s}"))
    };
    harness.run(vec![
        shows("M f.txt +2 -3 ", 1),
        shows("└ M longlong", 1),
        shows("longx.txt +", 0),
        // changed further once staged: in both sections, each its own
        keys("j space"),
        shows("M f.txt +2 -3 ", 1),
        outside(|path| std::fs::write(path.join("f.txt"), "changed\nmore\nyet\n").unwrap()),
        keys("ctrl-r"),
        shows("M f.txt +2 -3 ", 1),
        shows("M f.txt +1 ", 1),
        // a commit's files
        keys("tab 2 j enter 3 ]"),
        shows("M f.txt +1 -1 ", 1),
    ]);
}

// The panel filling the window, None when all show.
fn zoomed(expected: Option<ZoomPanel>) -> Vec<Step> {
    check(move |app| assert_eq!(app.ctx.layout.borrow().zoomed, expected))
}

// z fills the window with the focused panel, drawn alone; z, esc or leaving the panel shows all of
// them again, esc doing nothing else meanwhile.
#[test]
fn test_zoom_fills_the_window_with_the_focused_panel() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    let titles = [
        "[1] Unstaged",
        "[2] Staged",
        "[3] Commit",
        "[1] Branches",
        "[2] Commits",
        "Info",
    ];
    let only = move |shown: &'static [&'static str]| {
        screen(move |s| {
            for title in titles {
                assert_eq!(s.contains(title), shown.contains(&title), "{title}\n{s}");
            }
        })
    };
    let page = &["[1] Unstaged", "[2] Staged", "[3] Commit"][..];
    harness.run(vec![
        only(page),
        keys("z"),
        zoomed(Some(ZoomPanel::Unstaged)),
        only(&["[1] Unstaged"]),
        // the status bar says how to go back
        screen(|s| assert!(s.lines().last().unwrap().contains("all panels"), "{s}")),
        // no border to resize by
        check(|app| assert!(!app.app_keys().takes(UserEvent::ResizeLeft))),
        keys("z"),
        only(page),
        // into the diff, another panel
        keys("z enter"),
        local_scope(Scope::LocalChangesDiff),
        zoomed(None),
        keys("z"),
        only(&[]),
        // the popup lists esc for what it does
        check(|app| assert!(!app.panel_keys().takes(UserEvent::Cancel))),
        keys("esc"),
        zoomed(None),
        local_scope(Scope::LocalChangesDiff),
        keys("esc 3 esc z"),
        only(&["[3] Commit"]),
        // the graph page shows whole
        keys("tab"),
        zoomed(None),
        keys("z"),
        zoomed(Some(ZoomPanel::Sidebar)),
        only(&["[1] Branches"]),
        keys("esc 2 z"),
        zoomed(Some(ZoomPanel::Commits)),
        only(&["[2] Commits"]),
        keys("ctrl-r"),
        only(&["[2] Commits"]),
        // opening the details shows them
        keys("enter"),
        zoomed(None),
        keys("z"),
        zoomed(Some(ZoomPanel::Details)),
        only(&["Info"]),
        keys("esc"),
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
        only(&["[1] Branches", "[2] Commits", "Info"]),
    ]);
}

// Each panel filling the window, and a popup over it, draw at every size.
#[test]
fn test_zoom_and_popups_draw_at_every_size() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    let sizes = || {
        vec![Step::Act(Box::new(|app: &mut App| {
            for (width, height) in (0..40).flat_map(|w| (0..16).map(move |h| (w, h))) {
                app.prepare_render(Rect::new(0, 0, width, height));
                let backend = ratatui::backend::TestBackend::new(width, height);
                let mut terminal = ratatui::Terminal::new(backend).unwrap();
                terminal.draw(|f| app.render(f, &[])).unwrap();
            }
        }))]
    };
    let mut steps = vec![];
    for panel in ["1", "2", "esc 1 enter", "esc 3 esc", "tab", "2", "2 enter"] {
        steps.extend([keys(panel), keys("z"), sizes(), keys("z")]);
    }
    steps.extend([keys("2 z b"), sizes()]);
    harness.run(steps);
}

// A popup dims what is around it, but the status bar with its keys and the selected row.
#[test]
fn test_a_popup_dims_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let bright = |expected: bool| {
        vec![Step::Act(Box::new(move |app: &mut App| {
            let backend = ratatui::backend::TestBackend::new(SIZE.0, SIZE.1);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let frame = terminal.draw(|f| app.render(f, &[])).unwrap();
            let theme = &app.ctx.color_theme;
            let colored = |y: u16| {
                let mut cells = (0..SIZE.0).map(|x| &frame.buffer[(x, y)]);
                cells.any(|c| c.symbol().trim() != "" && c.fg != theme.muted_fg)
            };
            // the page bar and the first panels' titles, above the popup
            assert_eq!([colored(0), colored(1)], [expected; 2]);
            assert!(colored(SIZE.1 - 1), "the status bar is dimmed");
            // the labels lose their rounded ends with their background: the page and the branch
            let capped = |y: u16| (0..SIZE.0).any(|x| frame.buffer[(x, y)].symbol() == LEFT_CAP);
            assert_eq!([capped(0), capped(2)], [expected; 2]);
            let selected = |c: &ratatui::buffer::Cell| c.bg == theme.list_selected_bg;
            assert!(frame.buffer.content.iter().any(selected));
        }))]
    };
    harness.run(vec![
        bright(true),
        keys("b"),
        check(|app| assert!(app.visible_dialog().is_some())),
        bright(false),
        keys("esc esc"),
        check(|app| assert!(app.shell.dialog.is_none())),
        bright(true),
    ]);
}

// The label of a branch has the color of its line in the graph, in the list and in the details, and
// only the checked-out one is filled with it and bold, whatever row is selected.
#[test]
fn test_branch_labels_have_the_color_of_their_line() {
    use ratatui::style::{Color, Modifier};

    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["update-ref", "refs/remotes/far/feat", "feat"]);
    git(&path, &["tag", "v9", "feat"]);

    // each label on the page: its name, color and whether it is filled with it and bold
    let labels = |details_of: &'static str| {
        vec![Step::Act(Box::new(move |app: &mut App| {
            let graph = crate::graph::calc_graph(app.repository, None, &Default::default());
            let set = crate::color::GraphColorSet::new(&Default::default());
            let params = crate::graph::ImageParams::new(&set, CellWidthType::Double, true);
            let colors = params.branch_colors(&graph);
            let line = |subject: &str| {
                let row = graph.commits.iter().position(|c| c.subject == subject);
                let [r, g, b, _] = colors[graph.layout.branch_of[row.unwrap()]].0;
                Color::Rgb(r, g, b)
            };
            assert_ne!(line("c2"), line("feat1"));
            // a label's words, or its fill, are 4 tenths lighter than its color
            let light = |color: Color| {
                let Color::Rgb(r, g, b) = color else {
                    panic!("{color} is not RGB")
                };
                let lighter =
                    |c: u8, text: u8| ((u16::from(c) * 6 + u16::from(text) * 4) / 10) as u8;
                Color::Rgb(lighter(r, 0xCD), lighter(g, 0xD6), lighter(b, 0xF4))
            };

            let backend = ratatui::backend::TestBackend::new(SIZE.0, SIZE.1);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let frame = terminal.draw(|f| app.render(f, &[])).unwrap();
            let mut found = vec![];
            // but the page bar and the status bar
            for y in 1..SIZE.1 - 1 {
                let row: Vec<_> = (0..SIZE.0).map(|x| &frame.buffer[(x, y)]).collect();
                for label in row.split(|c| c.symbol() == LEFT_CAP).skip(1) {
                    let label = label.split(|c| c.symbol() == RIGHT_CAP).next().unwrap();
                    let name: String = label.iter().map(|c| c.symbol()).collect();
                    let name = name.split(' ').next_back().unwrap().to_string();
                    let last = label.last().unwrap();
                    let bold = last.modifier.contains(Modifier::BOLD);
                    found.push((name, if bold { last.bg } else { last.fg }, bold));
                }
            }
            let of_c2 = vec![("master".to_string(), light(line("c2")), true)];
            let of_feat1 = vec![
                ("feat".to_string(), light(line("feat1")), false),
                ("far/feat".to_string(), light(line("feat1")), false),
                (
                    "v9".to_string(),
                    light(app.ctx.color_theme.list_ref_tag_fg),
                    false,
                ),
            ];
            let details = if details_of == "c2" {
                &of_c2
            } else {
                &of_feat1
            };
            found.sort_by_key(|label| label.0.clone());
            let mut expected = [&of_c2[..], &of_feat1, details].concat();
            expected.sort_by_key(|label| label.0.clone());
            assert_eq!(found, expected);
        }))]
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        mouse_on("c2", TestGesture::Click),
        detail_focus(DetailFocus::List, DetailTab::Info),
        labels("c2"),
        keys("j"),
        labels("feat1"),
    ]);
}

// On a narrow screen the sidebar shrinks to its number, leaving the room to the commits, and grows
// back while it has the focus; on a wide one it always shows.
#[test]
fn test_sidebar_shrinks_on_a_narrow_screen() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![vec![Step::Act(Box::new(|app: &mut App| {
        let shown = |app: &mut App, width: u16| {
            app.prepare_render(Rect::new(0, 0, width, 24));
            let backend = ratatui::backend::TestBackend::new(width, 24);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let frame = terminal.draw(|f| app.render(f, &[])).unwrap();
            let text: String = frame.buffer.content.iter().map(|c| c.symbol()).collect();
            assert!(text.contains("[1]"));
            text.contains("[1] Branches")
        };
        for (width, wide) in [(80, false), (99, false), (100, true)] {
            assert_eq!(shown(app, width), wide, "{width}");
        }
        app.focus_sidebar();
        assert!(shown(app, 80));
        app.blur_sidebar();
        assert!(!shown(app, 80));
        assert!(shown(app, 160));
    }))]]);
}

// The status bar of a page shows the main keys only; those left out are in the keys list, and shown
// by a window, which has no such list.
#[test]
fn test_status_bar_shows_the_main_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["remote", "add", "origin", "."]);
    let mut harness = Harness::new(&path, launch());
    let actions = |app: &App| {
        let line = app.fit_key_hints(500).to_string();
        let action = |hint: &str| hint.split_once(' ').unwrap().1.to_string();
        line.split(" • ").map(action).collect::<Vec<_>>()
    };
    harness.run(vec![
        check(move |app| {
            let main = ["keys list", "push", "pull", "fetch", "switch page"];
            assert_eq!(actions(app), main);
        }),
        keys("@"),
        check(move |app| assert!(actions(app).contains(&"keys".to_string()))),
    ]);
}

// Dragging over the text of the commit message selects it, copies it once released, and keeps it
// selected to delete or type over; from no text it selects none and copies nothing.
#[test]
fn test_drag_over_the_message_selects_and_copies_it() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    let copied = dir.path().join("copied");
    let ctx = Rc::get_mut(&mut harness.ctx).unwrap();
    let command = format!("cat > '{}'", copied.display());
    ctx.core_config.external.clipboard = crate::config::ClipboardConfig::Custom {
        commands: vec!["sh".into(), "-c".into(), command],
    };
    let copies = move |expected: Option<&'static str>| {
        let copied = copied.clone();
        outside(move |_| {
            let text = std::fs::read_to_string(&copied).ok();
            assert_eq!(text.as_deref(), expected);
            let _ = std::fs::remove_file(&copied);
        })
    };
    let drafted = |expected: &'static str| check(move |app| assert_eq!(draft(app), expected));
    harness.run(vec![
        keys("3"),
        typing("a title"),
        keys("enter"),
        typing("some body"),
        keys("esc 1"),
        // from the files, which had the focus
        mouse_at("a title", (2, 0), TestGesture::DragBy(2, 0)),
        copies(Some("tit")),
        check(|app| assert!(app.is_typing() && app.shell.press.is_none())),
        keys("backspace"),
        drafted("a le\n\nsome body"),
        // while typing in the other box, released off the panel
        mouse_at("some body", (5, 0), TestGesture::DragBy(-60, 0)),
        copies(Some("some b")),
        typing("X"),
        drafted("a le\n\nXody"),
        // the line between the boxes
        mouse_at("a le", (1, 1), TestGesture::DragBy(2, 0)),
        copies(None),
        check(|app| assert!(app.is_typing())),
        drafted("a le\n\nXody"),
        // no longer selected once typing stopped
        mouse_at("a le", (0, 0), TestGesture::DragBy(3, 0)),
        copies(Some("a le")),
        keys("esc e backspace"),
        drafted("a l\n\nXody"),
    ]);
}

// A click anywhere on the panel of the commit message types in it, not only on its boxes, the caret
// moving to the text clicked; a click on no text leaves it where it was, at the end.
#[test]
fn test_click_on_the_message_panel_types_in_it() {
    // the text drawn there and the cells from it, then the message once "!" is typed
    for (text, offset, expected) in [
        ("title", (2, 0), "ti!tle\n\nbody"),
        ("title", (30, 0), "title!\n\nbody"),
        ("body", (1, 0), "title\n\nb!ody"),
        // under the last line, on the last line
        ("body", (1, 1), "title\n\nb!ody"),
        // the padding beside a line, at its start
        ("body", (-1, 0), "title\n\n!body"),
        // the title, on the border dragged too, the line between the boxes and the bottom border
        ("[3] Commit", (0, 0), "title!\n\nbody"),
        ("title", (1, 1), "title\n\nbody!"),
        ("[ ] Amend", (12, 0), "title\n\nbody!"),
    ] {
        for typing_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (_, mut harness) = local_changes_harness(dir.path());
            harness.run(vec![
                keys("3"),
                typing("title"),
                keys("enter"),
                typing("body"),
                match typing_first {
                    true => vec![],
                    false => keys("esc 1"),
                },
                mouse_at(text, offset, TestGesture::Click),
                check(move |app| assert!(app.is_typing(), "{text} {offset:?}")),
                typing("!"),
                check(move |app| assert_eq!(draft(app), expected, "{text} {offset:?}")),
            ]);
        }
    }
}

#[test]
fn test_click_while_typing_the_message_stops_typing() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    harness.run(vec![
        keys("3"),
        typing("abc"),
        check(|app| assert!(app.is_typing())),
        // the message kept, the click selecting the file and focusing the files
        mouse_on("b.txt", TestGesture::Click),
        check(|app| assert!(!app.is_typing())),
        check(|app| assert_eq!(draft(app), "abc")),
        check(|app| assert_eq!(local_change_path(app).as_deref(), Some("b.txt"))),
        local_scope(Scope::LocalChanges),
        // the diff focused from there too, typing again after the text
        mouse_at("abc", (3, 0), TestGesture::Click),
        typing("d"),
        mouse_on("1 b", TestGesture::Click),
        check(|app| assert!(!app.is_typing())),
        local_scope(Scope::LocalChangesDiff),
        check(|app| assert_eq!(draft(app), "abcd")),
    ]);
}

// A command that leaves no operation of its own to go on with, like a tag made while a merge is
// stopped on conflicts, keeps the graph: only one starting or going on with the operation, which
// waits on the local changes page, goes there.
#[test]
fn test_a_command_beside_an_operation_stopped_keeps_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let merge = crate::git::git_command()
        .args(["merge", "-q", "feat"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(!merge.status.success(), "{merge:?}");
    let mut harness = Harness::new(&path, launch());
    let tag = crate::git::GitTask::new(
        crate::git::GitCommand::Tag,
        &["t1"],
        "Tagging".into(),
        "Tagged".into(),
    );
    harness.run(vec![
        vec![Step::Event(Box::new(AppEvent::StartTask(tag)))],
        check(|app| {
            assert!(app.repository.operation_in_progress().is_some());
            assert!(matches!(app.view, View::List(_)));
        }),
    ]);
    assert_eq!(git(&path, &["tag", "--list"]), "t1\n");
}

#[test]
fn test_double_click_in_a_conflict_keeps_a_side() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let merge = crate::git::git_command()
        .args(["merge", "-q", "feat"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(!merge.status.success(), "{merge:?}");
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let kept = path.clone();
    harness.run(vec![
        // the conflicted file, under the root row, its conflict panel in place of the diff (whose
        // first line names f.txt too)
        mouse_at("Unstaged", (0, 2), TestGesture::Click),
        double_click("Current"),
        check(move |_| {
            assert_eq!(git(&kept, &["ls-files", "-u"]), "");
            assert_eq!(
                std::fs::read_to_string(kept.join("f.txt")).unwrap(),
                "a\nMASTER\nc\n"
            );
        }),
    ]);
}

// The side with fewer lines in a conflict is padded with the stripes of the split diff.
#[test]
fn test_conflict_padding_is_striped() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let merge = crate::git::git_command()
        .args(["merge", "-q", "feat"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(!merge.status.success(), "{merge:?}");
    // ours 3 lines, theirs 1: 2 rows of padding on the theirs side
    std::fs::write(
        path.join("f.txt"),
        "a\n<<<<<<< HEAD\nours 1\nours 2\nours 3\n=======\ntheirs 1\n>>>>>>> feat\nc\n",
    )
    .unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        mouse_at("Unstaged", (0, 2), TestGesture::Click),
        screen(|screen| {
            let row = |text| screen.lines().find(|l| l.contains(text)).unwrap();
            assert!(!row("ours 1").contains('╱'), "{screen}");
            assert!(row("ours 2").contains('╱'), "{screen}");
            assert!(row("ours 3").contains('╱'), "{screen}");
        }),
    ]);
}

#[test]
fn test_click_on_the_page_bar_switches_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        mouse_on("Local", TestGesture::Click),
        check(|app| assert!(matches!(app.view, View::LocalChanges(_)))),
        // the top bar comes first, before the commit section of the page
        mouse_on("Commit", TestGesture::Click),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        // as tab: the sidebar has the focus
        check(|app| assert!(app.shell.sidebar_focused())),
        // the page shown: nothing to switch
        mouse_on("Commit", TestGesture::Click),
        check(|app| assert!(matches!(app.view, View::List(_)))),
    ]);
}

#[test]
fn test_clicks_in_the_blame() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("enter 3 [ shift-b"),
        // a line's text, the commit shown at the top
        mouse_on("MASTER", TestGesture::Click),
        local_scope(Scope::FileHistoryPane),
        mouse_on("[1]", TestGesture::Click),
        local_scope(Scope::FileHistory),
        // a right click shows the keys of the blame
        mouse_on("MASTER", TestGesture::RightClick),
        check(|app| assert!(app.shell.menu.is_some())),
        keys("esc"),
        // the commit of a line, beside it: selected only, the window stays
        mouse_at("MASTER", (-6, 0), TestGesture::Click),
        check(|app| assert!(app.shell.overlay.is_some())),
        local_scope(Scope::FileHistory),
        // a double click shows it, as enter does
        mouse_at("MASTER", (-6, 0), TestGesture::Click),
        check(|app| assert!(app.shell.overlay.is_none())),
        check(|app| assert_eq!(selected_subject(app), "c2")),
    ]);
}

#[test]
fn test_click_in_the_timeline_selects_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("enter 3 [ shift-t"),
        // a line of the diff of the selected commit, c2
        mouse_on("MASTER", TestGesture::Click),
        local_scope(Scope::FileHistoryPane),
        // the older commit: selected only, the window stays
        mouse_on("c1", TestGesture::Click),
        check(|app| assert!(app.shell.overlay.is_some())),
        // later, a double click shows it, as enter does
        sleep(500),
        double_click("c1"),
        check(|app| assert!(app.shell.overlay.is_none())),
        check(|app| assert_eq!(selected_subject(app), "c1")),
    ]);
}

#[test]
fn test_double_click_on_an_action_in_the_keys_list_runs_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("?"),
        // a click selects it only
        mouse_on("New tag at the commit or ref", TestGesture::Click),
        check(|app| assert!(app.shell.overlay.is_some())),
        check(|app| assert!(!app.shell.dialog.is_some())),
        sleep(500),
        double_click("New tag at the commit or ref"),
        check(|app| assert!(app.shell.overlay.is_none())),
        check(|app| assert!(app.shell.dialog.is_some())),
    ]);
}

#[test]
fn test_clicks_in_the_command_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let focus = |focus| {
        check(move |app| {
            let Some(super::Overlay::CommandLog(state)) = &app.shell.overlay else {
                panic!("no command log");
            };
            assert_eq!(state.focus(), focus);
        })
    };
    harness.run(vec![
        // a command logged: feat checked out
        keys("j space enter"),
        keys("@"),
        mouse_on("Output", TestGesture::Click),
        focus(crate::widget::command_log::CommandLogFocus::Output),
        mouse_on("checkout", TestGesture::Click),
        focus(crate::widget::command_log::CommandLogFocus::Commands),
    ]);
}

#[test]
fn test_right_click_menu_in_every_panel() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("g.txt"), "new\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    let menu = || {
        let mut steps = check(|app| assert!(app.shell.menu.is_some()));
        steps.extend(keys("esc"));
        steps
    };
    let right_click = |text| mouse_on(text, TestGesture::RightClick);
    harness.run(vec![
        // c2, whose diff and blame have MASTER
        right_click("c2"),
        menu(),
        mouse_at("Branches", (0, 1), TestGesture::RightClick),
        menu(),
        // the details: the files and the diff of the changes tab, the preview of the files tab
        keys("esc enter 3 ]"),
        right_click("f.txt"),
        // selecting the hunks or the lines is a click's
        menu_has(&[], &[UserEvent::Confirm]),
        menu(),
        right_click("MASTER"),
        menu_has(&[], &[UserEvent::Confirm]),
        menu(),
        keys("]"),
        right_click("f.txt"),
        menu_has(&[], &[UserEvent::Confirm]),
        menu(),
        // the windows: the blame, the keys list, the command log
        keys("shift-b"),
        right_click("MASTER"),
        menu(),
        // the first action listed, under the name of the window in the bar at the top
        keys("esc esc ?"),
        mouse_at("Keys", (0, 2), TestGesture::RightClick),
        menu(),
        keys("esc @"),
        right_click("Output"),
        menu(),
        // the local changes
        keys("esc tab"),
        right_click("g.txt"),
        menu(),
    ]);
}

#[test]
fn test_click_after_the_files_reload_in_place_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    harness.run(vec![
        vec![Step::Locate("b.txt", (0, 0))],
        // a file added before b.txt, the rows moving under the frame drawn
        outside(|path| std::fs::write(path.join("a0.txt"), "x\n").unwrap()),
        // the files checked as the click comes, before the app draws again
        vec![Step::Together(vec![
            Step::Tick,
            Step::Mouse(TestGesture::Click),
        ])],
        check(|app| assert_eq!(local_change_path(app).as_deref(), Some(":/"))),
        // drawn again, a click acts
        mouse_on("b.txt", TestGesture::Click),
        check(|app| assert_eq!(local_change_path(app).as_deref(), Some("b.txt"))),
    ]);
}

// Beside the details too, the wheel scrolls the commits and leaves the one shown.
#[test]
fn test_wheel_beside_the_details_keeps_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..60 {
        let message = format!("commit-{i:02}");
        git(&path, &["commit", "-q", "--allow-empty", "-m", &message]);
    }
    let offset = |app: &App| app.view.as_list_state().unwrap().cursor().offset();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("enter"),
        keys("2"),
        mouse_on("commit-55", TestGesture::WheelDown),
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
        check(|app| assert_eq!(selected_subject(app), "commit-59")),
        check(move |app| assert_eq!(offset(app), WHEEL_ROWS)),
    ]);
}

#[test]
fn test_wheel_over_the_bars_switches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        mouse_on("Local", TestGesture::WheelDown),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        keys("enter"),
        mouse_at("Info", (6, 0), TestGesture::WheelDown),
        detail_focus(DetailFocus::Info, DetailTab::Info),
    ]);
}

#[test]
fn test_click_on_a_notice_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        vec![Step::Event(Box::new(AppEvent::NotifyWarn("warned".into())))],
        // over the commit list
        mouse_on("warned", TestGesture::Click),
        mouse_on("warned", TestGesture::RightClick),
        check(|app| assert!(matches!(app.view, View::List(_)))),
        check(|app| assert!(app.shell.menu.is_none())),
    ]);
}

#[test]
fn test_v_v_toggles_the_pick_of_a_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    std::fs::write(path.join("g.txt"), "new\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    let commits = |count: usize| {
        check(move |app| {
            let state = app.view.as_list_state().unwrap();
            assert_eq!(state.picked_commit_hashes().len(), count);
        })
    };
    let refs = |count: usize| check(move |app| assert_eq!(app.shell.sidebar.picked().len(), count));
    let files = |shown: &'static str| {
        screen(move |screen| assert!(screen.contains(shown), "{shown:?} not in\n{screen}"))
    };
    harness.run(vec![
        keys("v v"),
        commits(1),
        keys("v v"),
        commits(0),
        // a range picks all it covers, the picked one too
        keys("v v v j v"),
        commits(2),
        // the refs sidebar
        keys("esc 1 j v v"),
        refs(1),
        keys("v v"),
        refs(0),
        // the files of the local changes
        keys("esc tab 1 v v"),
        files("1 picked"),
        keys("v v"),
        screen(|screen| assert!(!screen.contains("picked"), "{screen}")),
    ]);
}

#[test]
fn test_visual_selects_the_commits_from_the_first_to_the_last_moved_to() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let picked = |count: usize| {
        check(move |app| {
            assert_eq!(
                app.view
                    .as_list_state()
                    .unwrap()
                    .picked_commit_hashes()
                    .len(),
                count
            );
        })
    };
    harness.run(vec![
        keys("v"),
        picked(1),
        keys("j j"),
        picked(3),
        // v ends the selection, the commits staying picked for the commands
        keys("v"),
        picked(3),
        // a new visual selection keeps them too
        keys("g v"),
        picked(3),
        // ended where it started, on a picked commit: v v unpicks it
        keys("v"),
        picked(2),
        keys("esc"),
        picked(0),
    ]);
}

#[test]
fn test_no_match_said_alike_on_every_page() {
    // the keys to a search, and the page they are on
    let pages = [
        ("", StartPage::Graph),
        // the file trees are filtered, their diff or preview searched
        ("3 [ enter", StartPage::Graph),
        ("3 [ shift-b l", StartPage::Graph),
        ("3 [ shift-t", StartPage::Graph),
        ("enter", StartPage::LocalChanges),
        // the refs sidebar
        ("1", StartPage::Graph),
    ];
    for (to_search, page) in pages {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        std::fs::write(path.join("f.txt"), "changed\n").unwrap();
        let mut harness = Harness::new(&path, Launch { page, ..launch() });
        let mut steps = vec![];
        if !to_search.is_empty() {
            steps.push(keys(to_search));
        }
        steps.extend([
            keys("/"),
            typing("zzz"),
            keys("enter n"),
            check(move |app| {
                let said = &app.shell.app_status.status_line;
                assert!(
                    matches!(said, StatusLine::SearchResult {
                        outcome: SearchOutcome::NotFound { query },
                        ..
                    } if query == "zzz"),
                    "{to_search:?} {said:?}"
                );
            }),
        ]);
        harness.run(steps);
    }
}

#[test]
fn test_found_match_counted_alike_on_every_page() {
    // the keys to a search, the page they are on, the query, and what it matches there
    let pages = [
        ("", StartPage::Graph, "feat1", 1),
        // the file trees are filtered, their diff or preview searched: c2's
        ("3 ] enter", StartPage::Graph, "MASTER", 1),
        ("3 [ enter", StartPage::Graph, "MASTER", 1),
        // the graph selects c2 first, whose file has an "a" line
        ("3 [ shift-b l", StartPage::Graph, "a", 2),
        // from feat1, whose file's history has it
        ("j 3 [ shift-t", StartPage::Graph, "feat1", 1),
        ("enter", StartPage::LocalChanges, "changed", 1),
    ];
    for (to_search, page, query, total) in pages {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        std::fs::write(path.join("f.txt"), "changed\n").unwrap();
        let mut harness = Harness::new(&path, Launch { page, ..launch() });
        let mut steps = vec![];
        if !to_search.is_empty() {
            steps.push(keys(to_search));
        }
        steps.extend([
            keys("/"),
            typing(query),
            keys("enter"),
            check(move |app| {
                let said = &app.shell.app_status.status_line;
                // which match it is on depends on the order the page shows them in, the count
                // doesn't
                assert!(
                    matches!(said, StatusLine::SearchResult {
                        outcome: SearchOutcome::Found { total: found, query: asked, .. },
                        ..
                    } if *found == total && asked == query),
                    "{to_search:?} {said:?}"
                );
            }),
        ]);
        harness.run(steps);
    }
}

#[test]
fn test_diff_keys_alike_on_every_page() {
    // the keys into a diff, at its hunks, and the page they are on
    let pages = [
        ("3 ] enter", StartPage::Graph),
        ("3 [ shift-t l", StartPage::Graph),
        ("enter", StartPage::LocalChanges),
    ];
    // what the keys popup names enter and y y
    let named = |enter: Option<&'static str>, copy: &'static str, to: &'static str| {
        check(move |app| {
            let keys = app.keys_popup_keys();
            let action = |key: &str| {
                let label = keys.iter().find(|k| k.keys == key);
                label.map(|k| k.action.as_str())
            };
            assert_eq!(
                (action("enter"), action("yy")),
                (enter, Some(copy)),
                "{to:?}"
            );
        })
    };
    for (to, page) in pages {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        std::fs::write(path.join("f.txt"), "changed\n").unwrap();
        let mut harness = Harness::new(&path, Launch { page, ..launch() });
        harness.run(vec![
            keys(to),
            keys("shift-h"),
            named(Some("select lines"), "copy hunk", to),
            keys("shift-h enter shift-h"),
            // already on the lines, enter does nothing
            named(None, "copy line", to),
        ]);
    }
}

#[test]
fn test_search_shown_in_the_title_of_its_panel() {
    // the keys to the panel searched, the page they are on, and its title
    let panels = [
        ("3 ] enter", StartPage::Graph, "[3] Info"),
        ("3 [ shift-t", StartPage::Graph, "[1] Commits"),
        ("3 [ shift-t l", StartPage::Graph, "[2] Diff"),
        ("3 [ shift-b l", StartPage::Graph, "[2] Blame"),
        ("enter", StartPage::LocalChanges, "╭ / "),
    ];
    for (to, page, label) in panels {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        std::fs::write(path.join("f.txt"), "a\nchanged\nc\n").unwrap();
        let mut harness = Harness::new(&path, Launch { page, ..launch() });
        harness.run(vec![
            keys(to),
            keys("/ c enter"),
            screen(move |screen| {
                let title = screen.lines().find_map(|l| l.split_once(label));
                let title = title.map(|(_, rest)| rest.split('╮').next().unwrap());
                assert!(
                    title.is_some_and(|t| t.contains(" /c ")),
                    "{label}: {title:?}\n{screen}"
                );
            }),
        ]);
    }
}

#[test]
fn test_timeline_shows_a_commit_on_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["branch", "-q", "-D", "feat"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // f.txt in the files of c2, then c1, the commit before changing it
        keys("3 [ shift-t"),
        overlay("timeline"),
        keys("j enter"),
        overlay("none"),
        check(|app| {
            let View::Detail(view) = &app.view else {
                panic!("no details")
            };
            let commit = view.as_list_state().selected_commit_hash();
            assert_eq!(app.repository.commit(commit).unwrap().subject, "c1");
        }),
    ]);
}

#[test]
fn test_timeline_diff_applies_to_the_working_tree() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // the file as before c2
    std::fs::write(path.join("f.txt"), "a\nb\nc\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // f.txt in the files of c2, then the hunk of c2 applied from its diff
        keys("3 [ shift-t"),
        overlay("timeline"),
        keys("l space"),
        wait_for(|path| std::fs::read_to_string(path.join("f.txt")).unwrap() == "a\nMASTER\nc\n"),
    ]);
}

#[test]
fn test_diff_of_commits_stays_open_on_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // c1, the first, diffed with HEAD
        keys("shift-g shift-d"),
        check(|app| assert_eq!(compared(app), Some(vec!["f.txt".to_string()]))),
        keys("ctrl-r"),
        check(|app| assert_eq!(compared(app), Some(vec!["f.txt".to_string()]))),
        keys("esc"),
        check(|app| assert_eq!(compared(app), None)),
    ]);
}

#[test]
fn test_compare_follows_a_ref_the_launch_fetch_moves() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    pushed_elsewhere(dir.path(), "feat", "fetched.txt");
    // slow to answer, so the comparison is open before the fetch is done
    git(
        &path,
        &[
            "config",
            "remote.origin.uploadpack",
            "sleep 2; git-upload-pack",
        ],
    );
    let fetched =
        |path: &Path| git(path, &["log", "-1", "--format=%s", "origin/feat"]) == "fetched.txt\n";
    let mut harness = Harness::new(
        &path,
        Launch {
            fetch: true,
            ..launch()
        },
    );
    harness.run(vec![
        // origin/feat, diffed with HEAD
        keys("1 ] j l j shift-d"),
        check(|app| {
            assert_eq!(graph_note(app).as_deref(), Some("master ↔ origin/feat"));
            assert_eq!(compared(app), Some(vec!["f.txt".to_string()]));
        }),
        wait_for(fetched),
        tick(),
        check(|app| {
            assert_eq!(graph_note(app).as_deref(), Some("master ↔ origin/feat"));
            let paths = vec!["f.txt".to_string(), "fetched.txt".to_string()];
            assert_eq!(compared(app), Some(paths));
        }),
    ]);
}

// Git commands failing

// With a commit on master here, and another there.
fn diverged(dir: &Path) -> PathBuf {
    let path = with_remote(dir);
    pushed_elsewhere(dir, "master", "theirs.txt");
    std::fs::write(path.join("f.txt"), "a\nOURS\nc\n").unwrap();
    git(&path, &["commit", "-q", "-am", "ours"]);
    git(&path, &["fetch", "-q"]);
    path
}

#[test]
fn test_push_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = diverged(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // shown at once by another key
        keys("shift-p j"),
        screen(|screen| {
            assert!(screen.contains("1 commit to push"), "{screen}");
            assert!(screen.contains(" ours"), "{screen}");
            let warning = "origin/master has 1 commit master hasn't, pull first.";
            assert!(screen.contains(warning), "{screen}");
        }),
        keys("enter"),
        // the pull popup, set to the branch refused
        check(|app| {
            assert_notice(app, "origin/master has commits master hasn't");
            let task = app.visible_dialog().unwrap().command().unwrap().unwrap();
            assert_eq!(task.running, "Pulling origin/master");
        }),
        keys("enter"),
    ]);
    // it merged theirs
    git(
        &path,
        &["merge-base", "--is-ancestor", "origin/master", "master"],
    );
}

// [ goes to the parent of the selected commit and ] to its child, asking which one of several.
#[test]
fn test_go_to_the_parent_and_child() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["merge", "-q", "-s", "ours", "-m", "merge", "feat"]);
    let mut harness = Harness::new(&path, launch());
    let on = |subject: &'static str| {
        check(move |app| {
            let state = app.view.as_list_state().unwrap();
            let commit = app.repository.commit(state.selected_commit_hash());
            assert_eq!(commit.unwrap().subject, subject);
        })
    };
    harness.run(vec![
        on("merge"),
        // the second parent
        keys("[ l enter"),
        on("feat1"),
        keys("["),
        on("c1"),
        // no parent
        keys("["),
        on("c1"),
        // two children, the first with the key again
        keys("] ]"),
        check(|app| assert!(app.shell.dialog.is_none())),
        keys("]"),
        on("merge"),
        // over the details too, with the list focused
        keys("enter 2 [ ["),
        on("c2"),
        check(|app| assert!(matches!(app.view, View::Detail(_)))),
    ]);
}

#[test]
fn test_fetch_removes_the_branches_gone_when_checked() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let remote = dir.path().join("remote.git");
    git(&remote, &["branch", "-q", "-D", "feat"]);
    let mut harness = Harness::new(&path, launch());
    let tracked = || git(&path, &["for-each-ref", "refs/remotes/origin/feat"]);
    harness.run(vec![keys("f enter")]);
    assert_ne!(tracked(), "");
    harness.run(vec![keys("f j space enter")]);
    assert_eq!(tracked(), "");
}

// The checkbox starts as the config of the remote says, and wins over it.
#[test]
fn test_fetch_prunes_by_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    git(&path, &["config", "fetch.prune", "true"]);
    let mut harness = Harness::new(&path, launch());
    let shows =
        |command: &'static str| screen(move |screen| assert!(screen.contains(command), "{screen}"));
    harness.run(vec![
        keys("f j"),
        shows("[•] Remove branches gone from the remote"),
        shows("git fetch origin"),
        keys("space"),
        shows("git fetch --no-prune origin"),
    ]);
    git(&path, &["config", "remote.origin.prune", "false"]);
    harness.run(vec![
        keys("f j"),
        shows("[ ] Remove branches gone from the remote"),
        keys("space"),
        shows("git fetch --prune origin"),
    ]);
    // each remote by its own
    let url = dir.path().join("remote.git");
    git(&path, &["remote", "add", "second", url.to_str().unwrap()]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("f j"),
        shows("[ ] Remove branches gone from the remote"),
        keys("k l"),
        shows("[•] Remove branches gone from the remote"),
        shows("git fetch second"),
    ]);
}

// A push refused by a hook of the remote offers nothing: pulling wouldn't help.
#[test]
fn test_push_refused_by_a_hook() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    git(&path, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    let hook = dir.path().join("remote.git/hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("shift-p enter"),
        check(|app| {
            assert_notice(app, "git push failed: ! [remote rejected]");
            assert!(app.shell.dialog.is_none());
        }),
    ]);
}

// The keys forcing a push: down to the checkbox, the fifth field.
fn force_push() -> Vec<Step> {
    keys("shift-p j j j j space enter")
}

fn remote_subjects(path: &Path) -> String {
    git(path, &["fetch", "-q"]);
    git(path, &["log", "--format=%s", "origin/master"])
}

// A commit fetched but never in the branch was erased by a force push, unseen: spoon fetches in
// the background.
#[test]
fn test_force_push_over_commits_never_had_asks_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = diverged(dir.path());
    let mut harness = Harness::new(&path, launch());
    let at = path.clone();
    let theirs = move |_: &App| assert!(remote_subjects(&at).starts_with("theirs.txt\n"));
    harness.run(vec![
        keys("shift-p j j j j space"),
        screen(|screen| {
            assert!(
                screen.contains("Removes 1 commit from origin/master"),
                "{screen}"
            );
            assert!(screen.contains(" o: theirs.txt"), "{screen}");
        }),
        keys("enter"),
        screen(|screen| {
            assert!(
                screen.contains("origin/master has 1 commit master never had:"),
                "{screen}"
            );
            assert!(screen.contains(" o: theirs.txt"), "{screen}");
        }),
        // a stray enter doesn't push
        keys("enter"),
        check(|app| assert!(app.visible_dialog().is_some())),
        check(theirs),
        keys("space enter"),
        check(|app| assert!(app.shell.dialog.is_none())),
    ]);
    assert!(remote_subjects(&path).starts_with("ours\n"));
}

// Confirming the second popup pushes over the commits it shows only.
#[test]
fn test_force_push_over_refused_once_more_is_pushed() {
    let dir = tempfile::tempdir().unwrap();
    let path = diverged(dir.path());
    let mut harness = Harness::new(&path, launch());
    let elsewhere = dir.path().to_path_buf();
    let at = path.clone();
    harness.run(vec![
        force_push(),
        // and fetched meanwhile, as spoon does on launch
        check(move |_| {
            pushed_elsewhere(&elsewhere, "master", "more.txt");
            git(&at, &["fetch", "-q"]);
        }),
        keys("space enter"),
        // refused again, with both
        screen(|screen| {
            assert!(
                screen.contains("origin/master has 2 commits master never had:"),
                "{screen}"
            );
        }),
    ]);
    assert!(remote_subjects(&path).starts_with("more.txt\n"));
}

#[test]
fn test_force_push_after_an_unseen_push_says_to_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    pushed_elsewhere(dir.path(), "master", "theirs.txt");
    git(&path, &["commit", "-q", "--amend", "-m", "mine"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        force_push(),
        check(|app| {
            assert_notice(app, "origin/master isn't where the last fetch left it");
            assert!(app.shell.dialog.is_none());
        }),
    ]);
    assert!(remote_subjects(&path).starts_with("theirs.txt\n"));
}

// Rewriting your own pushed commit needs no second popup.
#[test]
fn test_force_push_of_an_amended_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    git(&path, &["commit", "-q", "--amend", "-m", "mine"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![force_push()]);
    assert!(remote_subjects(&path).starts_with("mine\n"));
}

#[test]
fn test_pull_conflicting_then_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let path = diverged(dir.path());
    // theirs changes f.txt too
    pushed_elsewhere(dir.path(), "master", "f.txt");
    git(&path, &["fetch", "-q"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("p enter"),
        check(|app| {
            assert_notice(app, "git pull failed: CONFLICT");
            assert!(matches!(app.view, View::LocalChanges(_)));
            assert!(app.repository.operation_in_progress().is_some());
            assert!(
                draft(app).starts_with("Merge branch 'master'"),
                "{}",
                draft(app)
            );
        }),
        keys("m a enter"),
        check(|app| {
            assert!(app.repository.operation_in_progress().is_none());
            // the merge's message went with it
            assert_eq!(draft(app), "");
        }),
    ]);
}

#[test]
fn test_stage_while_the_index_is_locked() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    std::fs::write(path.join(".git/index.lock"), "").unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![
        keys("space"),
        check(|app| assert_notice(app, "index.lock': File exists")),
    ]);
}

#[test]
fn test_new_repository_opens_and_makes_its_first_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "master"]);
    git(&path, &["config", "user.name", "t"]);
    git(&path, &["config", "user.email", "t@t"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    std::fs::write(path.join("f.txt"), "a\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // no commit to show the details of
        keys("enter j y"),
        keys("tab space 3"),
        typing("first"),
        keys("esc c"),
        screen(|screen| assert!(screen.contains("Commit to master"), "{screen}")),
        keys("enter"),
    ]);
    assert_eq!(git(&path, &["log", "--format=%s"]), "first\n");
}

#[test]
fn test_commit_refused_by_a_hook_keeps_the_message() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let hook = path.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\necho 'hook says no' >&2\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![
        keys("space 3"),
        typing("my message"),
        keys("esc c enter"),
        check(|app| {
            assert_notice(app, "git commit failed: hook says no");
            assert_eq!(draft(app), "my message");
        }),
    ]);
}

// The commit popup's checkbox skips the hook that refuses the commit.
#[test]
fn test_commit_skips_the_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let hook = path.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![
        keys("space 3"),
        typing("skipped"),
        keys("esc c space"),
        screen(|screen| {
            assert!(
                screen.contains("git commit --quiet --file=- --no-verify"),
                "{screen}"
            )
        }),
        keys("enter"),
    ]);
    assert_eq!(git(&path, &["log", "-1", "--format=%s"]), "skipped\n");
}

#[test]
fn test_checkout_refused_over_local_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // c1, the first commit
        keys("shift-g space enter"),
        check(|app| {
            assert_notice(app, "would be overwritten by checkout");
            assert!(app.repository.current_branch().as_deref() == Some("master"));
        }),
    ]);
}

#[test]
fn test_popup_checks_for_conflicts_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("j"),
        vec![Step::Act(Box::new(|app: &mut App| {
            // cherry-picking feat1, the second row, onto master, which changed its line of f.txt
            // too: the popup opens before the conflict is found, saying it looks for them
            let key = parse_key_event("shift-c").unwrap();
            app.handle_event(AppEvent::Key(key));
            let dialog = app.visible_dialog().expect("the popup");
            assert!(dialog.is_checking_conflicts());
            let backend = ratatui::backend::TestBackend::new(SIZE.0, SIZE.1);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let keys = app.keys_popup_keys();
            let frame = terminal.draw(|f| app.render(f, &keys)).unwrap();
            let text: String = frame.buffer.content.iter().map(|c| c.symbol()).collect();
            assert!(text.contains("Checking for conflicts…"));
        }))],
        // then the warning
        screen(|text| {
            assert!(!text.contains("Checking for conflicts…"), "{text}");
            assert!(text.contains("Conflicts at"), "{text}");
        }),
        keys("esc"),
    ]);
}

#[test]
fn test_revert_conflicting_then_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let head = git(&path, &["rev-parse", "HEAD"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // c1 made f.txt, which c2 changed since
        keys("shift-g u enter"),
        check(|app| {
            assert_notice(app, "git revert failed: CONFLICT");
            assert!(matches!(app.view, View::LocalChanges(_)));
        }),
        keys("m a enter"),
        check(|app| {
            assert!(app.repository.operation_in_progress().is_none());
            assert_eq!(draft(app), "");
        }),
    ]);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), head);
}

#[test]
fn test_discard_while_merging() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // feat and master changed the same line
    let merge = crate::git::git_command()
        .args(["merge", "-q", "feat"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(!merge.status.success());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // discarding restores files and moves no HEAD, which the merge stopped allows
        keys("tab d enter"),
        check(|app| {
            let notices = notices(app);
            assert!(
                !notices.iter().any(|n| n.contains("in progress")),
                "{notices:?}"
            );
        }),
    ]);
    let content = std::fs::read_to_string(path.join("f.txt")).unwrap();
    assert_eq!(content, "a\nMASTER\nc\n");
}

#[test]
fn test_squash_off_the_branch_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let mut steps = vec![keys("/")];
    steps.push(typing("feat1"));
    steps.push(keys("enter esc s"));
    steps.push(check(|app| {
        assert_notice(app, "is not on master, check it out first")
    }));
    harness.run(steps);
}

// The sidebar

#[test]
fn test_delete_tag_also_on_an_unreachable_remote_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    git(&path, &["tag", "v1"]);
    git(&path, &["push", "-q", "origin", "v1"]);
    git(&path, &["remote", "set-url", "origin", "/nowhere"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("1 ] ] j"),
        check(|app| {
            let selection = app.shell.sidebar.selection();
            assert_eq!(selection, RefSelection::Ref(NamedRef::Tag("v1".into())));
        }),
        // also from origin
        keys("d space enter"),
        check(|app| assert_notice(app, "git push failed")),
    ]);
    assert_eq!(git(&path, &["tag"]), "v1\n");
}

#[test]
fn test_edit_branch_upstream_only_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let mut harness = Harness::new(&path, launch());
    let mut steps = vec![keys("1 g e")];
    // renamed; e doesn't type into the upstream, l chooses a remote branch
    steps.push(typing("x"));
    steps.push(keys("esc j e l enter"));
    harness.run(steps);
    let branch = git(
        &path,
        &[
            "for-each-ref",
            "--format=%(refname:short) %(upstream:short)",
            "refs/heads/featx",
        ],
    );
    assert!(branch.starts_with("featx origin/"), "{branch}");
}

#[test]
fn test_add_remote_fetching_nothing_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let mut harness = Harness::new(&path, launch());
    let mut steps = vec![keys("1 ] j a")];
    steps.push(typing("bad"));
    steps.push(keys("esc j e"));
    steps.push(typing("/nonexistent/repo.git"));
    steps.push(keys("esc enter"));
    steps.push(check(|app| assert_notice(app, "git fetch failed")));
    harness.run(steps);
    // added, to edit or remove it
    assert_eq!(git(&path, &["remote"]), "bad\norigin\n");
}

// The popups of fetch, pull and push

#[test]
fn test_pressed_twice_runs_without_the_popup() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("f f"),
        check(|app| {
            assert!(app.shell.dialog.is_none());
            let done = &app.shell.app_status.status_line;
            assert!(
                matches!(done, StatusLine::NotificationSuccess(m) if m == "Fetched origin"),
                "{done:?}"
            );
        }),
    ]);
    assert!(path.join(".git/FETCH_HEAD").exists());
}

#[test]
fn test_pressed_once_the_popup_shows_after_a_while() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("f"),
        check(|app| {
            assert!(app.shell.dialog.is_some());
            assert!(app.visible_dialog().is_none());
        }),
        sleep(300),
        // shown, and the key still runs it
        check(|app| assert!(app.visible_dialog().is_some())),
        keys("f"),
        check(|app| assert!(app.shell.dialog.is_none())),
    ]);
    assert!(path.join(".git/FETCH_HEAD").exists());
}

#[test]
fn test_another_key_shows_the_popup_right_away() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("f j"),
        check(|app| assert!(app.visible_dialog().is_some())),
    ]);
    assert!(!path.join(".git/FETCH_HEAD").exists());
}

// Pulling a branch without an upstream merged the first branch of the remote, unseen.
#[test]
fn test_pull_pressed_twice_without_an_upstream_asks_for_the_branch() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    git(&path, &["checkout", "-q", "--no-track", "-b", "topic"]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("p p"),
        check(|app| assert!(app.visible_dialog().is_some())),
        screen(|screen| assert!(screen.contains("none chosen of 2"), "{screen}")),
        // confirming stays there, until one is chosen
        keys("enter"),
        check(|app| assert!(app.visible_dialog().is_some())),
        // the first one, feat, which conflicts
        keys("l enter"),
        check(|app| assert_notice(app, "git pull failed: CONFLICT")),
    ]);
}

// A branch tracking one of another name, like the main it was made from, was pushed onto it,
// unseen.
#[test]
fn test_push_pressed_twice_to_another_name_shows_the_popup() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    git(&path, &["checkout", "-q", "-b", "topic", "origin/master"]);
    git(&path, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    let on_remote = || git(&path, &["ls-remote", "origin", "refs/heads/master"]);
    let before = on_remote();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("shift-p shift-p"),
        check(|app| assert!(app.visible_dialog().is_some())),
    ]);
    assert_eq!(on_remote(), before);
    harness.run(vec![keys("shift-p enter")]);
    assert_ne!(on_remote(), before);
}

// Dropping a commit of master, confirmed once feat is checked out in a terminal, rewrote feat.
#[test]
fn test_popup_confirmed_on_another_branch_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let at = path.clone();
    let tips = || git(&path, &["for-each-ref", "refs/heads"]);
    let before = tips();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("d"),
        check(move |_| _ = git(&at, &["checkout", "-q", "feat"])),
        keys("enter"),
        check(|app| assert_notice(app, "master isn't checked out any more, nothing was done")),
    ]);
    assert_eq!(tips(), before);
}

// Commands run in the terminal, like the editor: here stand-ins for them, as the editor is
// chosen by the environment, which the tests running at once share

fn run_in_terminal(command: &[&str]) -> Vec<Step> {
    let command = command.iter().map(|a| a.into()).collect();
    vec![Step::Event(Box::new(AppEvent::RunExternal(command)))]
}

#[test]
fn test_command_in_the_terminal_reloads_after() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![
        check(|app| assert_eq!(app.repository.loaded_local_change_count(), 0)),
        // like an editor saving a file; run where the app is, which here isn't the repository
        run_in_terminal(&["sh", "-c", &format!("echo x > {}/new.txt", path.display())]),
        check(|app| {
            assert!(matches!(app.view, View::LocalChanges(_)));
            assert_eq!(app.repository.loaded_local_change_count(), 1);
            assert!(notices(app).is_empty());
        }),
    ]);
    assert_eq!(harness.loads.get(), 2);
}

#[test]
fn test_command_in_the_terminal_failing_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        run_in_terminal(&["false"]),
        check(|app| assert_notice(app, "false exited with non-zero status: exit status: 1")),
        run_in_terminal(&["/nonexistent/editor"]),
        check(|app| assert_notice(app, "Failed to execute /nonexistent/editor")),
    ]);
}

// The git command running in the background

#[test]
fn test_quit_waits_for_the_git_command_running() {
    let dir = tempfile::tempdir().unwrap();
    let path = with_remote(dir.path());
    git(
        &path,
        &[
            "config",
            "remote.origin.uploadpack",
            "sleep 1; git-upload-pack",
        ],
    );
    let mut harness = Harness::new(&path, launch());
    // fetching, then quit while it runs
    harness.run(vec![keys_at_once("f f q")]);
    assert!(harness.quit);
    // quit only once the fetch was done
    assert!(path.join(".git/FETCH_HEAD").exists());
}

#[test]
fn test_commit_made_clears_the_message() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![
        keys("space 3"),
        typing("my message"),
        keys("esc c enter"),
        check(|app| assert_eq!(draft(app), "")),
    ]);
    assert_eq!(git(&path, &["log", "-1", "--format=%s"]), "my message\n");
}

#[test]
fn test_fold_merge_keeps_the_focus_of_the_commit_list_in_the_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(
        &path,
        &["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "feat"],
    );
    git(&path, &["branch", "-q", "-d", "feat"]);
    let mut harness = Harness::new(&path, launch());
    let focused = |expected: DetailFocus| {
        check(move |app| {
            let View::Detail(view) = &app.view else {
                panic!("no details")
            };
            assert_eq!(view.focus(), expected);
        })
    };
    harness.run(vec![
        // the details on the changes tab, the commit list above them focused
        keys("3 ] 2"),
        focused(DetailFocus::List),
        // folding the merge draws the graph again, a new page from the same context
        keys("h"),
        check(|app| assert_eq!(app.shell.folded_merges.len(), 1)),
        focused(DetailFocus::List),
        // and into the details, which the focus leaves the list for
        keys("enter"),
        focused(DetailFocus::Files),
    ]);
}

#[test]
fn test_edit_opens_the_files_of_the_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let edits = |expected: bool| {
        check(move |app| {
            assert_eq!(
                app.view.keys().takes(crate::keybind::UserEvent::Edit),
                expected
            )
        })
    };
    // gone from the working tree, it can't be opened: the editor isn't run here
    std::fs::remove_file(path.join("f.txt")).unwrap();
    harness.run(vec![
        // not on the commits
        edits(false),
        // the files of the changes tab, and the diff beside them
        keys("3 ]"),
        edits(true),
        keys("enter"),
        edits(true),
        keys("e"),
        check(|app| assert_notice(app, "f.txt does not exist in the working tree")),
        // the files tab
        keys("esc ]"),
        edits(true),
    ]);
}

#[test]
fn test_refresh_keeps_the_focus_of_the_panels_in_the_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let focused = |expected: DetailFocus| {
        check(move |app| {
            let View::Detail(view) = &app.view else {
                panic!("no details")
            };
            assert_eq!(view.focus(), expected);
        })
    };
    harness.run(vec![
        // the diff beside the files of the changes tab, then refreshed
        keys("3 ] enter"),
        focused(DetailFocus::Pane),
        keys("ctrl-r"),
        focused(DetailFocus::Pane),
        // and the preview beside the files of the files tab
        keys("esc ] enter"),
        focused(DetailFocus::Pane),
        keys("ctrl-r"),
        focused(DetailFocus::Pane),
        // the files, back from the preview
        keys("esc"),
        focused(DetailFocus::Files),
        keys("ctrl-r"),
        focused(DetailFocus::Files),
    ]);
}

#[test]
fn test_refresh_keeps_the_focus_of_the_panels_on_the_local_changes_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "a\nCHANGED\nc\n").unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    // whether the diff beside the files has the keys, by what only it lists
    let in_diff = |expected: bool| {
        let listed = |app: &App| {
            app.view
                .keys()
                .hints()
                .iter()
                .any(|(_, short)| short == "stage hunk")
        };
        check(move |app| assert_eq!(listed(app), expected))
    };
    harness.run(vec![
        in_diff(false),
        // into the diff of the selected file, then refreshed
        keys("enter"),
        in_diff(true),
        keys("ctrl-r"),
        in_diff(true),
        // and back to the files
        keys("esc"),
        in_diff(false),
        keys("ctrl-r"),
        in_diff(false),
    ]);
}

#[test]
fn test_clearing_a_search_clears_its_status_line() {
    // the keys to a search, and the page they are on
    let pages = [
        ("", StartPage::Graph),
        // the file trees are filtered, their diff or preview searched
        ("3 ] enter", StartPage::Graph),
        ("3 [ shift-b l", StartPage::Graph),
        ("3 [ shift-t", StartPage::Graph),
        ("enter", StartPage::LocalChanges),
        // the refs sidebar
        ("1", StartPage::Graph),
    ];
    for (to_search, page) in pages {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        std::fs::write(path.join("f.txt"), "changed\n").unwrap();
        let mut harness = Harness::new(&path, Launch { page, ..launch() });
        let mut steps = vec![];
        if !to_search.is_empty() {
            steps.push(keys(to_search));
        }
        steps.extend([
            keys("/"),
            typing("f"),
            keys("enter"),
            check(move |app| {
                let said = &app.shell.app_status.status_line;
                assert!(
                    matches!(said, StatusLine::SearchResult { .. }),
                    "{to_search:?} {said:?}"
                );
            }),
            keys("esc"),
            check(move |app| {
                let said = &app.shell.app_status.status_line;
                assert!(matches!(said, StatusLine::None), "{to_search:?} {said:?}");
            }),
        ]);
        harness.run(steps);
    }
}

#[test]
fn test_compare_with_the_current_branch_dims_the_commits_off_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    // the commits shown with whether they are on the current branch, in any order, as the two
    // newest ones share a timestamp and either may come first
    let on_head = |app: &App| -> Vec<String> {
        let state = app.view.as_list_state().expect("a commit list");
        let mut shown: Vec<String> = state
            .on_head()
            .into_iter()
            .map(|(subject, on_head)| format!("{subject}{}", if on_head { "" } else { " dimmed" }))
            .collect();
        shown.sort();
        shown
    };
    harness.run(vec![
        check(move |app| assert_eq!(on_head(app), ["c1", "c2", "feat1 dimmed"])),
        // comparing with feat, its own commit stays dimmed, the graph loaded from the two refs
        compare_feat(),
        check(move |app| assert_eq!(on_head(app), ["c1", "c2", "feat1 dimmed"])),
    ]);
}

// What a sidebar diff compares, and whether the graph then dims the commits off the current
// branch: only when one of the two is it.
#[test]
fn test_compare_with_the_current_branch() {
    use crate::git::{NamedRef, Repository as Repo, Rev, SortCommit};
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let loaded = Repo::load(&path, SortCommit::Chronological, None).unwrap();
    let branch = |name: &str| Rev::Ref(NamedRef::Branch(name.into()));
    let compare = |base: Rev, target: Rev| super::Compare { base, target };

    // the current branch is master
    assert!(super::compare_with_head(
        &compare(branch("master"), branch("feat")),
        &loaded
    ));
    assert!(super::compare_with_head(
        &compare(Rev::Head, branch("feat")),
        &loaded
    ));
    // two others, or a commit, are not it
    assert!(!super::compare_with_head(
        &compare(branch("feat"), Rev::Commit("a".repeat(40).as_str().into())),
        &loaded
    ));
}

#[test]
fn test_the_graph_follows_the_sidebar_only_when_configured() {
    // the subject of the commit the graph selects
    fn selected(app: &App) -> String {
        let state = app.view.as_list_state().expect("a commit list");
        let hash = state.selected_commit_hash();
        app.repository.commit(hash).unwrap().subject.clone()
    }

    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());

    // by default the sidebar moves alone; leaving it selects the ref it was on, master's commit
    let first = Rc::new(RefCell::new(String::new()));
    let (start, unchanged) = (first.clone(), first.clone());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        check(move |app| *start.borrow_mut() = selected(app)),
        // the sidebar walks on to master
        keys("1 j j"),
        check(move |app| assert_eq!(selected(app), *unchanged.borrow())),
        keys("enter"),
        check(|app| assert_eq!(selected(app), "c2")),
    ]);

    // following it, the graph selects the commit of the ref the sidebar shows
    let mut harness = Harness::new(&path, launch());
    Rc::get_mut(&mut harness.ctx).unwrap().ui_config.refs.follow = true;
    harness.run(vec![
        keys("1 j j"),
        check(|app| assert_eq!(selected(app), "c2")),
    ]);
}

// The wheel and a scrollbar's thumb scroll a file tree past its selected row, which isn't drawn
// then: it was, above the rows shown, which panicked.
#[test]
fn test_wheel_scrolls_a_file_tree_off_its_selection() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..80 {
        std::fs::write(path.join(format!("u{i:02}.txt")), "x\n").unwrap();
    }
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    harness.run(vec![
        mouse_on("u01", TestGesture::WheelDown),
        draw(),
        // past the root row selected
        screen(|s| {
            assert!(
                s.lines().nth(2).unwrap().starts_with("│   │ ? u01.txt"),
                "{s}"
            )
        }),
        mouse_on("█", TestGesture::DragBy(0, 100)),
        draw(),
        screen(|s| assert!(s.contains("u79.txt"), "{s}")),
        check(|app| assert_eq!(local_change_path(app).as_deref(), Some(":/"))),
    ]);
}

// The mouse at the cell located last, right away, as the terminal sends it.
fn mouse_now(kind: MouseEventKind) -> Vec<Step> {
    vec![Step::Act(Box::new(move |app| {
        let (x, y) = LOCATED.with(|located| located.borrow().1);
        app.handle_mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }))]
}

// A window over the page takes the clicks: those in it leave the picks of the page under it.
#[test]
fn test_clicks_in_a_window_keep_the_picks_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("2 g v j v"),
        commits_picked(2),
        keys("?"),
        mouse_on("Cherry-pick", TestGesture::RightClick),
        vec![Step::Act(Box::new(|app| app.shell.menu = None))],
        commits_picked(2),
    ]);
}

// Pressing a scrollbar's thumb while typing a search ends it, as a click does.
#[test]
fn test_thumb_press_while_typing_a_search_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..120 {
        let message = format!("commit-{i:03}");
        git(&path, &["commit", "-q", "--allow-empty", "-m", &message]);
    }
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("2 /"),
        typing("commit"),
        check(|app| assert!(app.is_typing())),
        mouse_on("█", TestGesture::Click),
        check(|app| assert!(!app.is_typing())),
    ]);
}

// A thumb drag whose release never came, outside the terminal, ends at the next press.
#[test]
fn test_a_press_ends_a_thumb_drag_never_released() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..120 {
        let message = format!("commit-{i:03}");
        git(&path, &["commit", "-q", "--allow-empty", "-m", &message]);
    }
    let left = MouseButton::Left;
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        vec![Step::Locate("█", (0, 0))],
        mouse_now(MouseEventKind::Down(left)),
        check(|app| assert!(matches!(app.shell.press, Some(Press::Thumb(_))))),
        vec![Step::Locate("commit-110", (0, 0))],
        mouse_now(MouseEventKind::Down(left)),
        check(|app| assert!(!matches!(app.shell.press, Some(Press::Thumb(_))))),
    ]);
}

// The wheel, like a click on a border or a thumb, goes into a diff, no deeper.
#[test]
fn test_wheel_over_a_diff_stays_on_its_hunks() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut harness) = local_changes_harness(dir.path());
    let copies = |short: &'static str| {
        check(move |app| assert_eq!(app.panel_keys().describe(UserEvent::ShortCopy), Some(short)))
    };
    harness.run(vec![
        mouse_on("MASTER", TestGesture::WheelDown),
        local_scope(Scope::LocalChangesDiff),
        copies("copy hunk"),
        mouse_on("MASTER", TestGesture::WheelDown),
        copies("copy hunk"),
    ]);
}

// Pressing the thumb of a diff not gone into goes into it where it is scrolled, at the first hunk
// shown, the diff not jumping to its first hunk.
#[test]
fn test_thumb_press_goes_into_a_diff_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let lines: String = (0..300).map(|i| format!("line{i:03}\n")).collect();
    std::fs::write(path.join("long.txt"), &lines).unwrap();
    git(&path, &["add", "long.txt"]);
    git(&path, &["commit", "-q", "-m", "long"]);
    // a change every 20 lines, a hunk each
    let changed: String = (0..300)
        .map(|i| match i % 20 {
            0 => format!("CHANGED{i:03}\n"),
            _ => format!("line{i:03}\n"),
        })
        .collect();
    std::fs::write(path.join("long.txt"), changed).unwrap();
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let first_shown = |expected: &'static str| {
        screen(move |s| {
            let first = (0..300)
                .step_by(20)
                .map(|i| format!("CHANGED{i:03}"))
                .find(|change| s.contains(change.as_str()));
            assert_eq!(first.as_deref(), Some(expected), "{s}");
        })
    };
    harness.run(vec![
        keys("enter ctrl-d ctrl-d ctrl-d ctrl-d ctrl-d ctrl-d esc"),
        local_scope(Scope::LocalChanges),
        first_shown("CHANGED220"),
        vec![Step::Locate("█", (0, 0))],
        mouse_now(MouseEventKind::Down(MouseButton::Left)),
        local_scope(Scope::LocalChangesDiff),
        first_shown("CHANGED220"),
        // the hunk after it next, shown already
        keys("j"),
        first_shown("CHANGED220"),
    ]);
}

// While a branch's commits only show, this branch only shows all of them again from a commit with
// no branch, and from the current branch's when L shows it.
#[test]
fn test_this_branch_only_of_a_commit_shows_all_again() {
    use crate::keybind::UserEvent::ThisBranchOnly;
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let this = || {
        vec![Step::Act(Box::new(|app: &mut App| {
            app.run_event(ThisBranchOnly)
        }))]
    };
    harness.run(vec![
        // c2, master's
        keys("2 g"),
        this(),
        check(|app| assert_eq!(graph_note(app).as_deref(), Some("master only"))),
        // c1, of no branch
        keys("shift-g"),
        check(|app| assert_eq!(selected_subject(app), "c1")),
        check(|app| assert!(app.view.keys().takes(ThisBranchOnly))),
        this(),
        check(|app| assert_eq!(graph_note(app), None)),
        // L's, the current branch's
        keys("shift-l g"),
        check(|app| {
            assert!(matches!(
                app.shell.graph_filter,
                GraphFilter::BranchOnly(None)
            ))
        }),
        this(),
        check(|app| assert_eq!(graph_note(app), None)),
    ]);
}

// Enter on the list of a comparison shows the details of the selected commit over it, and esc brings
// the comparison back, the files it was on with it.
#[test]
fn test_details_over_a_comparison_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("g.txt"), "g\n").unwrap();
    git(&path, &["add", "g.txt"]);
    git(&path, &["commit", "-q", "-m", "c3"]);
    let shows = |parked: bool, paths: &'static [&'static str], selected: &'static str| {
        check(move |app| {
            assert!(compared(app).is_some());
            let View::Detail(view) = &app.view else {
                panic!("no details");
            };
            assert_eq!(view.compare_parked(), parked);
            assert_eq!(view.changed_paths(), paths);
            assert_eq!(view.selected_path().as_deref(), Some(selected));
        })
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        // c1 with HEAD: f.txt and g.txt, the second selected
        keys("2 shift-g shift-d j"),
        shows(false, &["f.txt", "g.txt"], "g.txt"),
        // the details of c3, selected in the list, over it
        keys("2 g g enter"),
        detail_focus(DetailFocus::Info, DetailTab::Info),
        keys("]"),
        shows(true, &["g.txt"], "g.txt"),
        keys("esc"),
        detail_focus(DetailFocus::List, DetailTab::Changes),
        shows(false, &["f.txt", "g.txt"], "g.txt"),
    ]);
}

// In a comparison with none picked, esc clears the search first, as its hint says.
#[test]
fn test_esc_in_a_comparison_clears_the_search_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let esc = |short: &'static str| {
        check(move |app| assert_eq!(app.panel_keys().describe(UserEvent::Cancel), Some(short)))
    };
    harness.run(vec![
        keys("2 shift-g shift-d 2 /"),
        typing("c"),
        keys("enter"),
        check(|app| assert!(compared(app).is_some())),
        esc("clear search"),
        keys("esc"),
        check(|app| assert!(compared(app).is_some())),
        esc("close diff"),
    ]);
}

#[test]
fn test_details_keep_the_filter_of_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("3 ] ] / x enter"),
        keys("ctrl-r"),
        check(|app| {
            let View::Detail(view) = &app.view else {
                panic!("not in the commit details");
            };
            assert_eq!(view.queries().files_filter.as_deref(), Some("x"));
        }),
        // drawn with the files loaded, see the assert in `DetailView::render`
        keys("j"),
        keys("tab tab"),
        keys("j"),
    ]);
}

#[test]
fn test_stage_while_the_index_is_locked_then_leave() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("f.txt"), "changed\n").unwrap();
    std::fs::write(path.join(".git/index.lock"), "").unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![
        keys_at_once("space tab"),
        check(|app| assert_notice(app, "index.lock': File exists")),
    ]);
}

// A held key loads the diff of the row it stops on, not of every row it passes.
#[test]
fn test_held_key_loads_where_it_stops() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..20 {
        std::fs::write(path.join(format!("n{i:02}.txt")), "x\n").unwrap();
    }
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![vec![Step::Act(Box::new(|app| {
        // the repeats of a held key, handled before the app draws again
        for _ in 0..10 {
            let j = AppEvent::Key(parse_key_event("j").unwrap());
            app.handle_event(j);
        }
        assert!(!app.view.is_loading());
    }))]]);
}

// A conflict resolved by hand isn't staged by the app's checks nor by opening the local changes
// page: staging takes the index's lock, which made a rebase continued meanwhile in a terminal stop
// halfway. Space on it stages it.
#[test]
fn test_conflict_resolved_by_hand_staged_with_space() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let merge = crate::git::git_command()
        .args(["merge", "-q", "feat"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(!merge.status.success());
    let mut harness = Harness::new(&path, launch());
    let unmerged = |path: &Path| git(path, &["ls-files", "-u"]);
    let (opened, checked, staged) = (path.clone(), path.clone(), path.clone());
    let resolve = |path: &Path| {
        std::fs::write(path.join("f.txt"), "a\nboth\nc\n").unwrap();
        std::fs::write(path.join("new.txt"), "new\n").unwrap();
    };
    harness.run(vec![
        // resolved while the graph is shown
        vec![Step::Outside(Box::new(resolve))],
        tick(),
        keys("tab"),
        check(move |app| {
            assert!(matches!(app.view, View::LocalChanges(_)));
            assert_ne!(unmerged(&opened), "");
        }),
        // its markers back, then removed while the page is shown, a check finding it
        vec![Step::Outside(Box::new(move |path| {
            git(path, &["checkout", "-q", "-m", "--", "f.txt"]);
            resolve(path);
        }))],
        tick(),
        check(move |_| assert_ne!(unmerged(&checked), "")),
        keys("space"),
        check(move |_| assert_eq!(unmerged(&staged), "")),
    ]);
}

// The files staged on another thread, which `check_idle` doesn't know of, aren't written meanwhile
// by a command or a reload started right after: leaving the page, refreshing and the sidebar's
// keys wait for them. They used to run alongside, both writing the index.
#[test]
fn test_commands_wait_for_the_files_staged() {
    // the keys, and the branch checked out after them
    let cases = [
        // feat checked out from the sidebar, focused once the graph shows
        ("space tab shift-g k k k k space enter", "feat"),
        // c1 checked out from the commit list, detaching HEAD
        ("space tab 2 shift-g space enter", ""),
        ("space ctrl-r", "master"),
    ];
    for (keys, branch) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        std::fs::write(path.join("n.txt"), "new\n").unwrap();
        let mut harness = Harness::new(
            &path,
            Launch {
                page: StartPage::LocalChanges,
                ..launch()
            },
        );
        harness.run(vec![vec![Step::Act(Box::new(move |app| {
            // pressed before the files are staged and shown, see `change_files`, handled with
            // what they send in one batch, as `App::run` does before drawing again
            for key in keys.split(' ') {
                app.ec.send(AppEvent::Key(parse_key_event(key).unwrap()));
            }
            while let Some(event) = app.ec.try_recv() {
                assert!(app.handle_event(event).is_none(), "{keys}");
            }
            assert!(app.view.is_files_loading(), "{keys}");
            let running = !app.ctx.running_tasks.borrow().is_empty();
            assert!(!running && !app.is_reloading(), "{keys}");
        }))]]);
        assert_eq!(
            git(&path, &["status", "--porcelain", "n.txt"]),
            "A  n.txt\n"
        );
        assert_eq!(git(&path, &["branch", "--show-current"]).trim(), branch);
    }
}

// The details of the commit moved to list its changes, loaded in the background or right away.
#[test]
fn test_details_list_the_changes_of_the_commit_moved_to() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let shows = |subject: &'static str| {
        check(move |app| {
            let View::Detail(view) = &app.view else {
                panic!("no details");
            };
            let hash = view.as_list_state().selected_commit_hash();
            assert_eq!(app.repository.commit(hash).unwrap().subject, subject);
        })
    };
    // c1 added it, the others changed it
    let lists = |text: &str| {
        let listed = text.contains("M f.txt") || text.contains("A f.txt");
        assert!(listed, "{text}");
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("enter"),
        screen(lists),
        // loaded in the background, shown once drawn
        keys("shift-j"),
        shows("feat1"),
        screen(lists),
        // loaded right away, before a key acts on them
        vec![Step::Act(Box::new(|app| {
            app.handle_event(AppEvent::Key(parse_key_event("shift-j").unwrap()));
            let View::Detail(view) = &mut app.view else {
                panic!("no details");
            };
            view.load_selected();
        }))],
        shows("c1"),
        screen(lists),
    ]);
}

// Esc never waits for what loads in the background: it closes the details while the changes of
// the commit moved to load, which stops them, and clears the filter of the local changes while
// their files are staged, which goes on. It used to wait for both.
#[test]
fn test_esc_acts_at_once_while_loading() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let key = |name: &str| AppEvent::Key(parse_key_event(name).unwrap());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("enter 3"),
        vec![Step::Act(Box::new(move |app| {
            app.handle_event(key("shift-j"));
            // the changes of feat1 start loading once drawn
            app.prepare_render(Rect::new(0, 0, SIZE.0, SIZE.1));
            assert!(app.view.is_loading());
            app.handle_event(key("esc"));
            assert!(app.shell.app_status.kept.is_empty());
            assert!(app.view.is_loading());
        }))],
        check(|app| assert!(matches!(app.view, View::List(_)))),
    ]);

    std::fs::write(path.join("n.txt"), "new\n").unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    let filtered = |app: &mut App| render(app).concat().concat().contains("filter: n");
    harness.run(vec![
        keys("/ n enter"),
        vec![Step::Act(Box::new(move |app| assert!(filtered(app))))],
        vec![Step::Act(Box::new(move |app| {
            app.handle_event(key("space"));
            app.handle_event(key("esc"));
            assert!(app.view.is_files_loading());
            assert!(!filtered(app));
        }))],
    ]);
    assert_eq!(
        git(&path, &["status", "--porcelain", "n.txt"]),
        "A  n.txt\n"
    );
}

// A key while the blame opens waits for it, acting on the blame once open rather than on the page
// under it; esc stops the opening, dropping the keys kept for it at once. They used to act on the
// page, then the window opened over it; and esc after them used to drop them only.
#[test]
fn test_keys_wait_for_the_blame_opening() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let head = git(&path, &["rev-parse", "HEAD"]).trim().to_string();
    let key = |name: &str| AppEvent::Key(parse_key_event(name).unwrap());
    let open = move || AppEvent::OpenBlame {
        commit: CommitHash::from(head.as_str()),
        path: "f.txt".into(),
        line: None,
    };
    let opened = open.clone();
    let reopened = open.clone();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        vec![Step::Act(Box::new(move |app| {
            app.handle_event(open());
            app.handle_event(key("j"));
            assert_eq!(app.shell.app_status.kept.len(), 1);
            let View::List(view) = &app.view else {
                panic!("no commit list");
            };
            // still on the first commit
            assert_eq!(view.as_list_state().position().0, 1);
        }))],
        overlay("blame"),
        keys("esc esc"),
        vec![Step::Act(Box::new(move |app| {
            app.handle_event(opened());
            app.handle_event(key("esc"));
            assert!(app.shell.opening.is_none());
        }))],
        overlay("none"),
        vec![Step::Act(Box::new(move |app| {
            app.handle_event(reopened());
            app.handle_event(key("j"));
            app.handle_event(key("esc"));
            assert!(app.shell.app_status.kept.is_empty());
            assert!(app.shell.opening.is_none());
        }))],
        overlay("none"),
    ]);
}

// Moving inside a diff while it reloads waits for it: space then stages the hunk moved to. The
// move used to be dropped, and space staged the hunk before it.
#[test]
fn test_moving_in_a_diff_reloading_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let lines: String = (0..40).map(|i| format!("line {i}\n")).collect();
    std::fs::write(path.join("g.txt"), &lines).unwrap();
    git(&path, &["add", "g.txt"]);
    git(&path, &["commit", "-q", "-m", "g"]);
    let changed = lines
        .replace("line 5\n", "five\n")
        .replace("line 30\n", "thirty\n");
    std::fs::write(path.join("g.txt"), changed).unwrap();
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![keys("enter"), keys_at_once("+ j space")]);
    let staged = git(&path, &["diff", "--cached", "-U0"]);
    assert!(
        staged.contains("+thirty") && !staged.contains("+five"),
        "{staged}"
    );
}

// The details open, and the local changes open again, at once, what they show loading on another
// thread; the keys acting on it wait for it. They used to load it before showing.
#[test]
fn test_details_and_local_changes_open_loading() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let key = |name: &str| AppEvent::Key(parse_key_event(name).unwrap());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        vec![Step::Act(Box::new(move |app| {
            app.ec.send(key("enter"));
            while let Some(event) = app.ec.try_recv() {
                app.handle_event(event);
            }
            app.prepare_render(Rect::new(0, 0, SIZE.0, SIZE.1));
            assert!(matches!(app.view, View::Detail(_)));
            assert!(app.view.is_loading());
        }))],
        // the local changes shown once, then the graph again
        keys("esc tab tab"),
        vec![Step::Act(Box::new(move |app| {
            app.handle_event(key("tab"));
            // shown before, they may have changed since
            assert!(matches!(app.view, View::LocalChanges(_)));
            assert!(app.view.is_files_loading());
        }))],
    ]);
}

// Enter in a popup still looking for conflicts waits for them, and once they are found doesn't
// run past the warning; the button can't be clicked meanwhile.
#[test]
fn test_popup_runs_once_its_conflicts_are_checked() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let head = git(&path, &["rev-parse", "HEAD"]);
    let key = |name: &str| AppEvent::Key(parse_key_event(name).unwrap());
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("j"),
        vec![Step::Act(Box::new(move |app| {
            // cherry-picking feat1 onto master, which changed its line of f.txt too
            app.handle_event(key("shift-c"));
            let dialog = app.visible_dialog().expect("the popup");
            assert!(dialog.is_checking_conflicts() && !dialog.can_run());
            app.handle_event(key("enter"));
            assert_eq!(app.shell.app_status.kept.len(), 1);
        }))],
        screen(|text| assert!(text.contains("Conflicts at"), "{text}")),
        check(|app| {
            assert!(app.visible_dialog().is_some());
            assert!(app.shell.app_status.kept.is_empty());
        }),
        keys("esc"),
    ]);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), head);
}

// Moving in the diff of the details while it reloads waits for it, as on the local changes page.
#[test]
fn test_moving_in_the_details_diff_reloading_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let lines: String = (0..40).map(|i| format!("line {i}\n")).collect();
    std::fs::write(path.join("g.txt"), &lines).unwrap();
    git(&path, &["add", "g.txt"]);
    git(&path, &["commit", "-q", "-m", "g"]);
    let changed = lines
        .replace("line 5\n", "five\n")
        .replace("line 30\n", "thirty\n");
    std::fs::write(path.join("g.txt"), changed).unwrap();
    git(&path, &["commit", "-q", "-am", "g2"]);
    let row = |app: &App| match &app.view {
        View::Detail(view) => view.focus_row(),
        _ => panic!("no details"),
    };
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("3 ]"),
        keys("enter"),
        detail_focus(DetailFocus::Pane, DetailTab::Changes),
        // on the second hunk, then back up to the first while the diff reloads
        keys("j"),
        check(move |app| assert!(row(app) > 10)),
        keys_at_once("+ k"),
        check(move |app| assert!(row(app) < 10, "{}", row(app))),
    ]);
}

// While amending, the files changed outside the app load again with the last commit's: the
// staged section kept showing them. It used to show the files loaded without it.
#[test]
fn test_amending_keeps_the_last_commit_staged_after_a_change_outside() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(
        &path,
        Launch {
            page: StartPage::LocalChanges,
            ..launch()
        },
    );
    harness.run(vec![
        keys("shift-a"),
        screen(|text| assert!(text.contains("f.txt"), "{text}")),
        outside(|path| std::fs::write(path.join("n.txt"), "new\n").unwrap()),
        tick(),
        screen(|text| assert!(text.contains("n.txt") && text.contains("f.txt"), "{text}")),
    ]);
}

// The details trees said nothing of the files picked, unlike the other panels picking rows.
#[test]
fn test_details_trees_say_how_many_are_picked() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let shown = |text: &'static str| {
        screen(move |screen| assert!(screen.contains(text), "{text:?} not in\n{screen}"))
    };
    harness.run(vec![
        keys("3 ] v v"),
        draw(),
        shown("1 picked"),
        keys("esc ] v v"),
        draw(),
        shown("1 picked"),
    ]);
}

// Esc in the details trees cleared the filter before the picked files, unlike every other list.
#[test]
fn test_esc_clears_the_picked_files_before_the_filter_of_the_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let filter = |expected: Option<&'static str>| {
        check(move |app| match &app.view {
            View::Detail(view) => {
                let queries = view.queries();
                let filter = match view.tab() {
                    DetailTab::Changes => queries.changes_filter,
                    _ => queries.files_filter,
                };
                assert_eq!(filter.as_deref(), expected);
            }
            _ => panic!("not in the commit details"),
        })
    };
    let picked = |shown: bool| {
        screen(move |screen| assert_eq!(screen.contains("1 picked"), shown, "{screen}"))
    };
    // and the hint of esc says so, as on local changes; it said "close"
    let esc_hint = |expected: &'static str| {
        check(move |app| {
            let hints = app.view.keys().hints();
            let esc = hints
                .iter()
                .find(|(events, _)| events.contains(&UserEvent::Cancel));
            assert_eq!(esc.map(|(_, hint)| hint.as_str()), Some(expected));
        })
    };
    harness.run(vec![
        keys("3 ] /"),
        typing("f"),
        keys("enter v v"),
        draw(),
        picked(true),
        esc_hint("clear picks"),
        keys("esc"),
        draw(),
        picked(false),
        filter(Some("f")),
        keys("esc"),
        filter(None),
        // the files tab alike
        keys("] /"),
        typing("f"),
        keys("enter v v esc"),
        draw(),
        picked(false),
        filter(Some("f")),
    ]);
}

// e on the local changes page took the file under the cursor only, unlike the details: not the
// picked files with the cursor on a folder, nor from the diff.
#[test]
fn test_edit_opens_the_picked_local_changes_from_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::create_dir(path.join("x")).unwrap();
    std::fs::write(path.join("x/a1"), "1\n").unwrap();
    std::fs::write(path.join("x/a2"), "2\n").unwrap();
    let mut harness = Harness::new(&path, launch());
    let edits = |expected: bool| {
        check(move |app| {
            assert_eq!(
                app.view.keys().takes(crate::keybind::UserEvent::Edit),
                expected
            )
        })
    };
    harness.run(vec![
        keys("tab 1 shift-g"),
        check(|app| assert_eq!(local_change_path(app).as_deref(), Some("x/a2"))),
        keys("v v k k"),
        check(|app| assert_eq!(local_change_path(app).as_deref(), Some("x"))),
        edits(true),
        keys("esc shift-g enter"),
        edits(true),
    ]);
}

// y f copies the file's absolute path in every diff and in the text of a file, as the keys doc
// says; the timeline's diff and the blame's text had none.
#[test]
fn test_full_path_copied_in_every_diff_and_text() {
    let pages = [
        ("3 ] enter", StartPage::Graph),
        ("3 [ enter", StartPage::Graph),
        ("shift-g enter", StartPage::LocalChanges),
        ("3 [ shift-t l", StartPage::Graph),
        // into the text, the blame opening on the commits
        ("3 [ shift-b l", StartPage::Graph),
    ];
    for (to, page) in pages {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        std::fs::write(path.join("f.txt"), "changed\n").unwrap();
        let mut harness = Harness::new(&path, Launch { page, ..launch() });
        harness.run(vec![
            keys(to),
            keys("shift-h"),
            check(move |app| {
                let keys = app.keys_popup_keys();
                assert!(keys.iter().any(|k| k.keys == "yf"), "{to:?}");
                // and said alike, from the one registration of them, see `register_file_text_keys`
                let help = app.focused_keys().working().help();
                let long = help
                    .iter()
                    .find(|(events, _)| events.contains(&UserEvent::FullCopy));
                assert_eq!(
                    long.map(|(_, long)| *long),
                    Some("Copy the absolute path of the file"),
                    "{to:?}"
                );
            }),
        ]);
    }
}

// In the diff of a folder in the details, y f copies the file of the hunk selected; it copied the
// folder. From the files, the picked files.
#[test]
fn test_full_path_in_a_folder_diff_is_the_file_of_its_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::create_dir(path.join("d")).unwrap();
    for file in ["d/a.txt", "d/b.txt"] {
        std::fs::write(path.join(file), "x\n").unwrap();
    }
    git(&path, &["add", "d"]);
    git(&path, &["commit", "-q", "-m", "folder"]);
    let copied = dir.path().join("copied");
    let mut harness = Harness::new(&path, launch());
    let ctx = Rc::get_mut(&mut harness.ctx).unwrap();
    let command = format!("cat > '{}'", copied.display());
    ctx.core_config.external.clipboard = crate::config::ClipboardConfig::Custom {
        commands: vec!["sh".into(), "-c".into(), command],
    };
    let read = |copied: &std::path::Path| std::fs::read_to_string(copied).unwrap();
    // o and y l on the folder in the files open no file: they aren't offered, as e isn't; they
    // were, doing nothing
    harness.run(vec![
        keys("3 ] k"),
        check(|app| {
            let keys = app.view.keys();
            assert!(!keys.takes(UserEvent::OpenInBrowser) && !keys.takes(UserEvent::CopyLink));
        }),
    ]);
    // the folder, above its first file the details open on
    harness.run(vec![keys("3 ] k enter shift-g y f")]);
    let expected = path.join("d/b.txt").canonicalize().unwrap();
    assert_eq!(std::path::Path::new(&read(&copied)), expected);
}

// The options of a search toggle only while it is typed, on every panel: the commit list's
// toggled outside it too.
#[test]
fn test_search_options_toggle_only_while_typing() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = Harness::new(&path, launch());
    let toggled = |expected: bool| {
        check(move |app| {
            let options = app.ctx.search_options.get();
            let config = &app.ctx.core_config.search;
            assert_eq!(options.smart_case != config.smart_case, expected);
        })
    };
    harness.run(vec![
        keys("ctrl-g"),
        toggled(false),
        keys("/"),
        typing("c"),
        keys("enter ctrl-g"),
        toggled(false),
        keys("/ ctrl-g"),
        toggled(true),
    ]);
}

// The notes of a panel's title come in one order everywhere: what it shows or has picked, then
// the search or filter. The stash popup put its filter first.
#[test]
fn test_title_notes_in_one_order_on_every_panel() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for name in ["keep1", "keep2", "other"] {
        std::fs::write(path.join(name), "x\n").unwrap();
    }
    let launch = Launch {
        page: StartPage::LocalChanges,
        ..launch()
    };
    let mut harness = Harness::new(&path, launch);
    let shown = |text: &'static str| {
        screen(move |screen| assert!(screen.contains(text), "{text:?} not in\n{screen}"))
    };
    harness.run(vec![
        // the local changes
        keys("1 /"),
        typing("keep"),
        keys("enter shift-g v v"),
        draw(),
        shown("1 picked · filter: keep"),
        // the stash popup
        keys("esc esc s esc j /"),
        typing("keep"),
        keys("enter"),
        draw(),
        shown("checked · filter: keep"),
    ]);
}

// y f in a diff copies the path of the file it shows, on every page: the local changes' copied
// the picked files instead, the details' the file of the diff.
#[test]
fn test_full_path_in_a_diff_is_its_file_even_with_files_picked() {
    for (page, to) in [
        (StartPage::LocalChanges, "1 shift-g k v v j enter"),
        (StartPage::Graph, "3 ] v v enter"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        std::fs::write(path.join("f.txt"), "changed\n").unwrap();
        std::fs::write(path.join("g.txt"), "new\n").unwrap();
        let copied = dir.path().join("copied");
        let mut harness = Harness::new(&path, Launch { page, ..launch() });
        let ctx = Rc::get_mut(&mut harness.ctx).unwrap();
        let command = format!("cat > '{}'", copied.display());
        ctx.core_config.external.clipboard = crate::config::ClipboardConfig::Custom {
            commands: vec!["sh".into(), "-c".into(), command],
        };
        let shown = match page {
            StartPage::LocalChanges => "g.txt",
            _ => "f.txt",
        };
        harness.run(vec![keys(to), keys("y f")]);
        let copied = std::fs::read_to_string(&copied).unwrap();
        let expected = path.join(shown).canonicalize().unwrap();
        assert_eq!(std::path::Path::new(&copied), expected, "{to:?}");
    }
}

// Whitespace left out of the diffs: a change of it only shows none, and no hunk can be staged or
// discarded, which would make a patch the file doesn't have; shown again, it can.
#[test]
fn test_whitespace_left_out_of_the_diffs_and_blame() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("w"), "one\ntwo\n").unwrap();
    git(&path, &["add", "w"]);
    git(&path, &["commit", "-q", "-m", "words"]);
    std::fs::write(path.join("w"), "    one\nthree\n").unwrap();
    git(&path, &["commit", "-q", "-a", "-m", "indented"]);
    std::fs::write(path.join("w"), "one\nfour\n").unwrap();
    let first = git(&path, &["rev-parse", "--short=7", "HEAD~1"]);
    let first: &'static str = first.trim().to_string().leak();
    let mut harness = Harness::new(&path, launch());
    let unstaged = |path: &Path| git(path, &["diff", "--name-only"]);
    harness.run(vec![
        keys("tab j enter"),
        screen(|screen| assert!(screen.contains("1         one"), "{screen}")),
        keys("shift-w"),
        screen(|screen| {
            assert!(screen.contains("1   1 one"), "{screen}");
            assert!(screen.contains("three"), "{screen}");
            assert!(screen.contains("whitespace ignored"), "{screen}");
        }),
        keys("space d"),
        check(|app| assert!(app.shell.dialog.is_none())),
        outside(move |path| assert_eq!(unstaged(path), "w\n")),
        // the window over the page too
        keys("shift-b"),
        screen(move |screen| assert!(screen.contains(first), "{screen}")),
        keys("shift-w"),
        screen(move |screen| {
            assert!(screen.contains("[2] Blame"), "{screen}");
            assert!(!screen.contains(first), "{screen}");
        }),
        keys("esc esc"),
        screen(|screen| assert!(screen.contains("1         one"), "{screen}")),
        keys("space"),
        outside(move |path| assert_eq!(unstaged(path), "")),
    ]);
}

// T on a folder: the commits changing a file under it, with their changes there only.
#[test]
fn test_timeline_of_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::create_dir(path.join("sub")).unwrap();
    for (file, message) in [
        ("sub/a", "adds a"),
        ("other", "adds other"),
        ("sub/b", "adds b"),
    ] {
        std::fs::write(path.join(file), message).unwrap();
        git(&path, &["add", file]);
        git(&path, &["commit", "-q", "-m", message]);
    }
    // files beside it, as named with its name first
    std::fs::write(path.join("sub2"), "").unwrap();
    git(&path, &["add", "sub2"]);
    git(&path, &["commit", "-q", "-m", "beside"]);
    std::fs::write(path.join("sub/a"), "changed").unwrap();
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        keys("tab j shift-t"),
        screen(|screen| {
            assert!(screen.contains("sub/"), "{screen}");
            assert!(screen.contains("adds b"), "{screen}");
            assert!(screen.contains("adds a"), "{screen}");
            assert!(!screen.contains("adds other"), "{screen}");
            assert!(!screen.contains("beside"), "{screen}");
        }),
        check(|app| {
            let keys = app.focused_keys();
            // no one file to open
            assert!(!keys.takes(UserEvent::Edit));
        }),
        // from its diff, the file of the hunk
        keys("[ l"),
        check(|app| assert!(app.focused_keys().takes(UserEvent::Edit))),
        keys("esc esc"),
        check(|app| assert!(app.shell.overlay.is_none())),
        // the root is the whole graph
        keys("k"),
        check(|app| assert!(!app.focused_keys().takes(UserEvent::Timeline))),
    ]);
}

// The popup of a commit warns of what is likely a mistake in it: conflict markers staged, and no
// branch checked out to keep it.
#[test]
fn test_commit_popup_warns_of_likely_mistakes() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    std::fs::write(path.join("marked"), "<<<<<<< HEAD\na\n").unwrap();
    git(&path, &["add", "marked"]);
    let mut harness = Harness::new(&path, launch());
    let popup = |markers: bool, detached: bool| {
        screen(move |screen| {
            assert!(screen.contains("Skip the commit hooks"), "{screen}");
            let shown = |text: &str| screen.contains(text);
            assert_eq!(shown("Conflict markers are left in marked"), markers);
            assert_eq!(shown("No branch is checked out"), detached, "{screen}");
        })
    };
    harness.run(vec![
        keys("tab c"),
        typing("subject"),
        keys("esc c j"),
        popup(true, false),
        keys("esc"),
        outside_git(&["reset", "-q"]),
        outside_git(&["checkout", "-q", "--detach"]),
        outside_git(&["add", "f.txt"]),
        outside(|path| {
            std::fs::write(path.join("f.txt"), "z\n").unwrap();
            git(path, &["add", "f.txt"]);
        }),
        keys("ctrl-r c j"),
        popup(false, true),
    ]);
}

// What the config says as the app starts: the lines around a change in a diff, and how long the
// hashes are.
#[test]
fn test_diff_context_and_hashes_follow_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["config", "diff.context", "5"]);
    git(&path, &["config", "core.abbrev", "12"]);
    let head = git(&path, &["rev-parse", "HEAD"]);
    let head: &'static str = head.trim().to_string().leak();
    Harness::new(&path, launch()).run(vec![
        check(|app| assert_eq!(app.ctx.diff_options.get().context, 5)),
        screen(move |screen| {
            assert!(screen.contains(&head[..12]), "{screen}");
            assert!(!screen.contains(&head[..13]), "{screen}");
        }),
    ]);
    // none is one, as git stages no hunk without any
    git(&path, &["config", "diff.context", "0"]);
    Harness::new(&path, launch()).run(vec![check(|app| {
        assert_eq!(app.ctx.diff_options.get().context, 1)
    })]);
}

// A message typed and not committed is there again at the next start; once committed, or cleared,
// it isn't.
#[test]
fn test_typed_message_kept_over_quitting() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let start = || {
        let mut harness = Harness::new(&path, launch());
        Rc::get_mut(&mut harness.ctx).unwrap().state_dir = Some(dir.path().join("state"));
        harness
    };
    std::fs::write(path.join("f.txt"), "z\n").unwrap();
    git(&path, &["add", "f.txt"]);
    let has = |message: &'static str| check(move |app| assert_eq!(draft(app), message));
    let mut harness = start();
    harness.run(vec![
        keys("tab c"),
        typing("half"),
        keys("enter"),
        typing("typed"),
        keys("esc q"),
    ]);
    assert!(harness.quit);
    // the page never opened, it is still kept
    start().run(vec![keys("q")]);
    // amending, the message typed before it
    start().run(vec![
        keys("tab"),
        has("half\n\ntyped"),
        keys("shift-a"),
        has("c2"),
        keys("q"),
    ]);
    start().run(vec![
        keys("tab"),
        has("half\n\ntyped"),
        keys("c c"),
        has(""),
        keys("q"),
    ]);
    assert_eq!(git(&path, &["log", "-1", "--format=%s"]), "half\n");
    start().run(vec![keys("tab"), has("")]);
}

// Rebasing a branch on top of others: they are left behind, unless its popup is asked to move them
// along; one checked out in another worktree isn't moved, and is marked in the sidebar.
#[test]
fn test_rebase_moves_the_branches_in_between_when_checked() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    // feat1, feat2 and feat3 on each other, off c1
    git(&path, &["checkout", "-q", "feat"]);
    git(&path, &["reset", "-q", "--hard", "feat~"]);
    for (branch, file) in [("low", "1"), ("elsewhere", "2"), ("top", "3")] {
        git(&path, &["checkout", "-q", "-b", branch]);
        std::fs::write(path.join(file), "").unwrap();
        git(&path, &["add", file]);
        git(&path, &["commit", "-q", "-m", branch]);
    }
    let other = dir.path().join("other");
    let other = other.to_str().unwrap();
    git(&path, &["worktree", "add", "-q", other, "elsewhere"]);
    let subject = |path: &Path, revision: &str| git(path, &["log", "-1", "--format=%s", revision]);
    let mut harness = Harness::new(&path, launch());
    harness.run(vec![
        screen(|screen| {
            let row = |name: &str| screen.lines().find(|line| line.contains(name)).unwrap();
            assert!(row("elsewhere worktree").contains("elsewhere"), "{screen}");
            assert!(!screen.contains("top worktree"), "{screen}");
        }),
        keys("1 g l"),
        keys("/"),
        typing("master"),
        keys("enter r j"),
        screen(|screen| {
            assert!(
                screen.contains("[ ] Also move low (--update-refs)"),
                "{screen}"
            );
            assert!(screen.contains("git rebase --autostash master"), "{screen}");
        }),
        keys("space"),
        screen(|screen| {
            let command = "git rebase --autostash --update-refs master";
            assert!(screen.contains(command), "{screen}");
        }),
        keys("enter"),
        outside(move |path| {
            assert_eq!(subject(path, "low~"), "c2\n");
            assert_eq!(subject(path, "top~3"), "c2\n");
            assert_eq!(subject(path, "elsewhere~2"), "c1\n");
        }),
    ]);
}

// `path` started with its `newest` commits only, `at_start` done to the app before the others land.
fn from_newest(
    path: &Path,
    newest: usize,
    launch: Launch,
    at_start: impl FnOnce(&mut App) + 'static,
) -> Harness {
    let mut harness = Harness::new(path, launch);
    harness.loader.newest = newest;
    harness.at_start = Some(Box::new(at_start));
    harness
}

fn press(app: &mut App, keys: &str) {
    for key in keys.split(' ') {
        let _ = app.handle_event(AppEvent::Key(parse_key_event(key).unwrap()));
    }
}

fn subjects(app: &App) -> Vec<String> {
    let commits = app.repository.all_commits().iter();
    commits.map(|c| c.subject.clone()).collect()
}

// The app starts with the newest commits, the others landing after. A key looking among those
// waits for them; the others act at once.
#[test]
fn test_newest_commits_show_before_the_others_load() {
    // the newest commits first shown, the keys pressed then, whether they wait, and the commit
    // selected in the end
    for (newest, pressed, waits, selected) in [
        (1, "shift-g", true, "c1"),
        (1, "/ f e a t enter", true, "feat1"),
        (1, "[", true, "c1"),
        // moving stays where it went, and the parent of c2, c1, isn't loaded
        (2, "j", false, "feat1"),
        (2, "k", false, "c2"),
        // the branches: feat, then master
        (1, "1 g", false, "feat1"),
        (1, "1 g enter", true, "feat1"),
        // moved on since, the list keeps its own selection
        (1, "1 g esc k", false, "c2"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        let mut harness = from_newest(&path, newest, launch(), move |app| {
            assert_eq!(subjects(app), ["c2", "feat1"][..newest], "{pressed:?}");
            assert!(app.loads_older_commits());
            press(app, pressed);
            let kept = !app.shell.app_status.kept.is_empty();
            assert_eq!(kept, waits, "{pressed:?}");
        });
        let ctx = Rc::get_mut(&mut harness.ctx).unwrap();
        ctx.ui_config.refs.follow = true;
        harness.run(vec![check(move |app| {
            assert_eq!(subjects(app), ["c2", "feat1", "c1"], "{pressed:?}");
            assert!(!app.repository.is_newest_only());
            assert!(app.shell.app_status.kept.is_empty(), "{pressed:?}");
            assert_eq!(selected_subject(app), selected, "{pressed:?}");
        })]);
    }
}

// With no more commits than the app starts with, or than `--max-count`, they load once.
#[test]
fn test_all_commits_shown_first_load_once() {
    for (max_count, newest) in [(None, 4), (Some(2), 2), (Some(1), 2)] {
        let dir = tempfile::tempdir().unwrap();
        let path = repository(dir.path());
        let mut harness = Harness::new(&path, launch());
        harness.loader.newest = newest;
        harness.loader.options.max_count = max_count;
        harness.run(vec![]);
        assert_eq!(harness.loads.get(), 1, "{max_count:?} {newest}");
    }
}

// Started on HEAD, checked out on a commit older than those first shown.
#[test]
fn test_initial_selection_of_an_older_head() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    git(&path, &["checkout", "-q", "feat"]);
    let launch = Launch {
        selection: InitialSelection::Head,
        ..launch()
    };
    let selected = check(|app| assert_eq!(selected_subject(app), "feat1"));
    from_newest(&path, 1, launch, |_| {}).run(vec![selected]);
}

// The others failing to load says so and leaves the newest usable: the keys waiting for them act.
#[test]
fn test_older_commits_failing_to_load_keep_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let broken = path.join(".git/refs/heads/broken");
    let mut harness = from_newest(&path, 2, launch(), move |app| {
        // loaded again with a branch git can't read
        std::fs::write(&broken, format!("{}\n", "1".repeat(40))).unwrap();
        let context = app.view.refresh_context().unwrap();
        app.start_reload(super::Restore::Current(Box::new(context)));
        press(app, "shift-g");
    });
    harness.run(vec![check(|app| {
        assert_notice(app, "git rev-list failed");
        assert_eq!(subjects(app), ["c2", "feat1"]);
        assert_eq!(selected_subject(app), "feat1");
    })]);
}

// The graph of all the commits is wider than that of the newest: its cells are picked again.
#[test]
fn test_cells_fit_the_whole_graph() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    for i in 0..90 {
        // each its own commit
        let message = format!("x{i}");
        let args = ["commit-tree", "HEAD^{tree}", "-p", "HEAD~", "-m", &message];
        let commit = git(&path, &args);
        git(&path, &["branch", &format!("b{i}"), commit.trim()]);
    }
    let mut harness = from_newest(&path, 1, launch(), |_| {});
    harness.run(vec![]);
    let cells = harness.ctx.graph.borrow().cell_width_type;
    assert_eq!(cells, CellWidthType::Single);
}

// The primary branch on a commit older than those first shown isn't warned about as missing.
#[test]
fn test_older_primary_branch_is_not_missing() {
    let dir = tempfile::tempdir().unwrap();
    let path = repository(dir.path());
    let mut harness = from_newest(&path, 1, launch(), |app| {
        assert_eq!(notices(app), [""; 0]);
    });
    harness.loader.options.primary_branch = Some("feat".into());
    harness.run(vec![check(|app| assert_eq!(notices(app), [""; 0]))]);
}
