use std::{cmp::Reverse, rc::Rc};

use ratatui::{
    crossterm::event::KeyEvent,
    layout::Rect,
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::Widget,
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::{
    app::App,
    context::AppContext,
    event::{AppEvent, Sender},
    keybind::{Scope, UserEvent},
    keys::{register_moving_keys, KeyList, Keys},
    layout::{RowMap, Target},
    search::SearchKind,
    view::{detail::DetailView, list::ListView, query_status, BlameView, TimelineView},
    widget::tree_query::{register_typing_keys, type_query, typing_keys},
    widget::{
        command_log::CommandLogState,
        git_dialog::GitDialog,
        local_changes::LocalChangesState,
        style::{
            divider, key_span, mark_selected_row, panel_title, placeholder, render_panel,
            render_panel_scrollbar, ListCursor,
        },
        tree_query::{highlighted_text, name_matches, TreeQuery},
    },
};

// The keys list, over the page, like lazygit's: the actions of the focused panel first, which
// enter runs, under a heading for each kind, then those of the other panels, to read; / filters them by what they do.
#[derive(Debug)]
pub struct HelpView {
    rows: Vec<HelpRow>,
    // the rows the filter keeps under their headings
    shown: Vec<Shown>,
    cursor: ListCursor,
    query: TreeQuery,
    // the width of what the actions do as last drawn, wrapped to it
    text_width: usize,
    // the filter applied, which the query has only while typed
    filter: Option<String>,

    ctx: Rc<AppContext>,
    tx: Sender,
}

// The width of the column of the keys, which nearly all fit, like "ctrl-d/ctrl-u"; the others go on
// in the lines under theirs, see `Shown::More`.
const KEY_COLUMN: usize = 14;

// A line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    // the empty line above a heading but the first; like headings, never selected
    Gap,
    Heading(String),
    // the index of its row
    Action(usize),
    // the line, from 1, of the action of the row that its first has no room for; never selected
    More { row: usize, line: usize },
}

// The keys in lines of the column, broken after a "/" between two of them.
fn key_lines(keys: &str) -> Vec<String> {
    let mut lines = vec![String::new()];
    for key in keys.split_inclusive('/') {
        let line = lines.last_mut().expect("never empty");
        if !line.is_empty() && line.width() + key.width() > KEY_COLUMN {
            lines.push(key.into());
        } else {
            line.push_str(key);
        }
    }
    lines
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HelpRow {
    keys: String,
    text: &'static str,
    place: Place,
}

// Where an action of the list works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    // in the focused panel, run by this event, under the heading of the kind
    Here(Kind, UserEvent),
    // in another part of the app, named so
    Elsewhere(&'static str),
}

impl HelpRow {
    // Its keys and what it does in lines, as many as they need, the text `width` wide.
    fn lines(&self, width: usize) -> Vec<(String, String)> {
        let keys = key_lines(&self.keys);
        let texts = textwrap::wrap(self.text, width.max(1));
        let line = |i: usize| {
            let key = keys.get(i).cloned().unwrap_or_default();
            (
                key,
                texts.get(i).map(ToString::to_string).unwrap_or_default(),
            )
        };
        (0..keys.len().max(texts.len())).map(line).collect()
    }

    fn heading(&self) -> String {
        match self.place {
            Place::Here(kind, _) => kind.title().into(),
            Place::Elsewhere(place) => format!("Elsewhere: {place}"),
        }
    }
}

// The kinds of the actions of the focused panel, in the order of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    // whatever they do, see `Usage`
    MostUsed,
    Selection,
    Commit,
    Branch,
    File,
    Copy,
    View,
    Move,
    App,
}

impl Kind {
    fn title(self) -> &'static str {
        match self {
            Kind::MostUsed => "Most used",
            Kind::Selection => "Selection",
            Kind::Commit => "Commits",
            Kind::Branch => "Branches, tags and remotes",
            Kind::File => "Files",
            Kind::Copy => "Copy and open",
            Kind::View => "View",
            Kind::Move => "Move and search",
            Kind::App => "App",
        }
    }
}

// The most actions listed as used most, and the fewest times one ran to be.
const MOST_USED: usize = 5;
const OFTEN: usize = 3;

// Whether the action is counted to be listed first when used most: not those moving about or
// stepping back, which run all the time.
pub fn is_counted(event: UserEvent) -> bool {
    event != UserEvent::Cancel && !matches!(kind(event), Kind::Move | Kind::App)
}

fn kind(event: UserEvent) -> Kind {
    use UserEvent::*;
    match event {
        Confirm | Select | ToggleSelect | Cancel | DialogEdit => Kind::Selection,
        Commit | ToggleAmend | Continue | Abort | Skip | CherryPick | Squash | Revert | Reset
        | AmendCommit | DropCommit => Kind::Commit,
        Checkout | Merge | Rebase | CreateTag | CreateBranch | CreateRef | DeleteRef | EditRef
        | Fetch | FetchAll | Pull | Push => Kind::Branch,
        Stash | Discard | Ignore | Edit | ResetFile | Blame | Timeline => Kind::File,
        ShortCopy | FullCopy | CopyLink | OpenInBrowser => Kind::Copy,
        Diff | ActiveBranchOnly | ThisBranchOnly | ToggleTreeView | IncreaseDiffContext
        | DecreaseDiffContext | ToggleWrap | ToggleWhitespace | ToggleZoom | ResizeLeft
        | ResizeRight | ResizeUp | ResizeDown => Kind::View,
        NavigateUp | NavigateDown | NavigateRight | NavigateLeft | SelectUp | SelectDown
        | GoToTop | GoToBottom | ScrollUp | ScrollDown | Wheel(_) | PageUp | PageDown
        | HalfPageUp | HalfPageDown | GoToNext | GoToPrevious | Search | SearchTargetToggle
        | SmartCaseToggle | FuzzyToggle | FocusPanel(_) | FocusLeft | FocusRight | FocusUp
        | FocusDown | NextFile | PreviousFile | NextFolder | PreviousFolder | NextTab
        | PreviousTab | NextSection | PreviousSection | OlderCommit | NewerCommit | GoToParent
        | GoToChild => Kind::Move,
        ForceQuit | Quit | HelpToggle | KeysToggle | SwitchPage | CommandLog | Refresh
        | DismissNotifications | Unknown => Kind::App,
    }
}

impl HelpView {
    // The list for the focused panel, whose keys are `here`, named as they are bound in `scope`.
    pub fn new(ctx: Rc<AppContext>, tx: Sender, here: &KeyList, scope: Scope) -> HelpView {
        let rows = build_rows(&ctx, here, scope);
        let mut help = HelpView {
            rows,
            shown: vec![],
            cursor: ListCursor::default(),
            query: TreeQuery::default(),
            filter: None,
            text_width: usize::MAX,
            ctx,
            tx,
        };
        help.apply_filter();
        help
    }

    // The keys of the list, see `Keys`.
    pub fn register_keys(k: &mut Keys<Self>) {
        use UserEvent::*;
        k.add(&[Confirm], "run", "Run the selected action")
            .when(|v| v.selected_event().is_some());
        k.add(&[Search], "filter", "Filter the actions by what they do");
        k.add(&[Cancel], "clear filter", "Clear the filter, then close")
            .when(|v| v.filter.is_some());
        k.add(&[HelpToggle, Cancel], "close", "Close the keys list")
            .when(|v| v.filter.is_none());
        k.quiet(&[HelpToggle], "Close the keys list")
            .when(|v| v.filter.is_some());
        register_moving_keys(k, |_| true, "Select the next/previous action");
        k.quiet(&[SelectDown, SelectUp], "Select the next/previous action");
    }

    pub fn keys(&self) -> KeyList {
        if self.query.is_editing() {
            return typing_keys(SearchKind::Names);
        }
        let mut keys = Keys::of(self);
        Self::register_keys(&mut keys);
        keys.list()
    }

    pub fn is_typing(&self) -> bool {
        self.query.is_editing()
    }

    // A key typed into the filter, which applies right away.
    pub fn type_key(&mut self, key: KeyEvent) {
        if type_query(&self.ctx, &mut self.query, key, SearchKind::Names).is_some() {
            self.filter = self.query.typed_filter().map(String::from);
            self.apply_filter();
        }
        self.tx
            .send(query_status(&self.ctx, &self.query, SearchKind::Names));
    }

    pub fn handle_event(&mut self, event: UserEvent) {
        match event {
            UserEvent::Confirm => {
                if let Some(event) = self.selected_event() {
                    self.tx.send(AppEvent::RunAction(event));
                }
            }
            UserEvent::Search => {
                self.query.start_filter(self.filter.as_deref());
                self.tx
                    .send(query_status(&self.ctx, &self.query, SearchKind::Names));
            }
            // the filter first
            UserEvent::Cancel if self.filter.is_some() => {
                self.filter = None;
                self.apply_filter();
            }
            UserEvent::HelpToggle | UserEvent::Cancel => self.tx.send(AppEvent::CloseOverlay),
            event => {
                let from = self.cursor.selected();
                self.cursor.navigate(event, self.shown.len());
                self.leave_heading(from);
            }
        }
    }

    // Selects the action the mouse points at, see `View::point`.
    pub fn point(&mut self, target: Target, row: Option<usize>) -> bool {
        if target != Target::KeysList {
            return false;
        }
        if let Some(row) = row {
            self.cursor.select(row, self.shown.len());
        }
        true
    }

    // The selection moved from the line `from`: past the lines which aren't an action, the way it
    // moved, or back where the list ends.
    fn leave_heading(&mut self, from: usize) {
        let last = self.shown.len().saturating_sub(1);
        let mut at = self.cursor.selected();
        let mut up = at < from;
        while !matches!(self.shown.get(at), None | Some(Shown::Action(_))) {
            up = if up { at > 0 } else { at == last };
            at = if up { at - 1 } else { at + 1 };
        }
        self.cursor.select(at, self.shown.len());
    }

    // The event the selected row runs, None on an action of another panel.
    fn selected_event(&self) -> Option<UserEvent> {
        let Shown::Action(row) = self.shown.get(self.cursor.selected())? else {
            return None;
        };
        match self.rows[*row].place {
            Place::Here(_, event) => Some(event),
            Place::Elsewhere(_) => None,
        }
    }

    fn apply_filter(&mut self) {
        self.lay_out();
        self.cursor.select(0, self.shown.len());
        self.leave_heading(0);
    }

    // The lines of the actions the filter keeps.
    fn lay_out(&mut self) {
        let options = self.ctx.search_options.get();
        let filter = self.filter.as_deref();
        self.shown.clear();
        let mut heading = String::new();
        for (i, row) in self.rows.iter().enumerate() {
            if filter.is_some_and(|f| !name_matches(row.text, f, options)) {
                continue;
            }
            if row.heading() != heading {
                heading = row.heading();
                if !self.shown.is_empty() {
                    self.shown.push(Shown::Gap);
                }
                self.shown.push(Shown::Heading(heading.clone()));
            }
            self.shown.push(Shown::Action(i));
            let lines = 1..row.lines(self.text_width).len();
            self.shown
                .extend(lines.map(|line| Shown::More { row: i, line }));
        }
    }

    // Wraps what the actions do to `width`, the same one selected.
    fn wrap_to(&mut self, width: usize) {
        if width == self.text_width {
            return;
        }
        let selected = self.shown.get(self.cursor.selected()).cloned();
        self.text_width = width;
        self.lay_out();
        if let Some(at) = self
            .shown
            .iter()
            .position(|line| Some(line) == selected.as_ref())
        {
            self.cursor.select(at, self.shown.len());
        }
    }

    pub fn render(&mut self, f: &mut Frame, area: Rect) {
        // one panel, like the command log's
        let ctx = self.ctx.clone();
        let theme = &ctx.color_theme;
        let actions = self.shown.iter();
        let actions = actions.filter(|line| matches!(line, Shown::Action(_)));
        let notes = [actions.count().to_string()]
            .into_iter()
            .chain(self.query.indicator(self.filter.as_deref()));
        let title = panel_title("Keys", notes, true, theme);
        let panel = area;
        let inner = render_panel(f.buffer_mut(), panel, title, true, theme);
        ctx.layout.borrow_mut().frame(Target::KeysList, panel);
        if self.shown.is_empty() {
            placeholder("No action matches the filter", theme).render(inner, f.buffer_mut());
        }
        // at most a third of the width, for the text; 2 columns around it
        let key_width = KEY_COLUMN.min(inner.width as usize / 3);
        self.wrap_to((inner.width as usize).saturating_sub(key_width + 4));
        let height = inner.height as usize;
        let total = self.shown.len();
        let scrolloff = ctx.ui_config.common.scrolloff as usize;
        let offset = self.cursor.fit(height, total, scrolloff);
        let thumb = render_panel_scrollbar(f.buffer_mut(), panel, total, offset, true, theme);
        ctx.layout
            .borrow_mut()
            .record_thumb(Target::KeysList, thumb);
        // a click on a heading hits no row
        let lines = self.shown.iter().enumerate().skip(offset).take(height);
        let shown = RowMap::Lines(
            lines
                .clone()
                .map(|(n, line)| match line {
                    Shown::Action(_) => Some(n),
                    Shown::More { line, .. } => Some(n - line),
                    Shown::Gap | Shown::Heading(_) => None,
                })
                .collect(),
        );
        ctx.layout
            .borrow_mut()
            .record(Target::KeysList, inner, shown);

        // keys are ASCII names, cut to the column; from the left, under the heading
        let key_column = |keys: &str| {
            let keys: String = keys.chars().take(key_width).collect();
            key_span(format!("  {keys:<key_width$}  "), theme)
        };
        let filter = self.filter.as_deref();
        let options = ctx.search_options.get();
        for (n, line) in lines {
            let y = inner.y + (n - offset) as u16;
            let area = Rect::new(inner.x, y, inner.width, 1);
            let (row, line) = match line {
                Shown::Action(row) => (*row, 0),
                Shown::More { row, line } => (*row, *line),
                Shown::Heading(heading) => {
                    let rule = (inner.width as usize).saturating_sub(heading.width() + 1);
                    let heading = Line::from(vec![
                        Span::raw(format!("{heading} ")).fg(theme.fg).bold(),
                        divider(rule, theme),
                    ]);
                    heading.render(area, f.buffer_mut());
                    continue;
                }
                Shown::Gap => continue,
            };
            let row = &self.rows[row];
            let (keys, text) = row.lines(self.text_width).swap_remove(line);
            let style = Style::default().fg(match row.place {
                Place::Here(..) => theme.fg,
                Place::Elsewhere(_) => theme.muted_fg,
            });
            let mut spans = vec![key_column(&keys)];
            spans.extend(highlighted_text(
                &text,
                text.len(),
                style,
                filter,
                options,
                theme,
            ));
            Line::from(spans).render(area, f.buffer_mut());
            if n - line == self.cursor.selected() {
                mark_selected_row(f.buffer_mut(), inner, y, true, theme);
            }
        }
    }
}

// The actions of the focused panel (its keys `here`, with those of the whole app), then those of
// the other parts of the app, each once.
fn build_rows(ctx: &AppContext, here: &KeyList, scope: Scope) -> Vec<HelpRow> {
    let (keybind, usage) = (&ctx.keybind, ctx.usage.borrow());
    let mut rows: Vec<HelpRow> = here
        .working()
        .help()
        .into_iter()
        // the list itself is open
        .filter(|(events, _)| !events.contains(&UserEvent::HelpToggle))
        .map(|(events, text)| HelpRow {
            keys: keybind.short_keys(scope, &events),
            text,
            place: Place::Here(kind(events[0]), events[0]),
        })
        .collect();
    let mut often: Vec<&mut HelpRow> = (rows.iter_mut())
        .filter(|row| usage.of(row.text) >= OFTEN)
        .collect();
    often.sort_by_key(|row| Reverse(usage.of(row.text)));
    for row in often.into_iter().take(MOST_USED) {
        if let Place::Here(kind, _) = &mut row.place {
            *kind = Kind::MostUsed;
        }
    }
    // each kind in the order the panel registers its keys, the most useful first
    rows.sort_by_key(|row| match row.place {
        Place::Here(Kind::MostUsed, _) => (Kind::MostUsed, Reverse(usage.of(row.text))),
        Place::Here(kind, _) => (kind, Reverse(0)),
        Place::Elsewhere(_) => (Kind::App, Reverse(0)),
    });
    for (title, scopes, helps) in sections() {
        for (events, text) in helps {
            if rows.iter().any(|row| row.text == text) {
                continue;
            }
            let mut keys: Vec<String> = scopes
                .iter()
                .map(|scope| keybind.short_keys(*scope, &events))
                .filter(|keys| !keys.is_empty())
                .collect();
            keys.dedup();
            rows.push(HelpRow {
                keys: keys.join("/"),
                text,
                place: Place::Elsewhere(title),
            });
        }
    }
    rows
}

type Section = (
    &'static str,
    &'static [Scope],
    Vec<(Vec<UserEvent>, &'static str)>,
);

// Each part of the app with all the keys it registers, whatever its state, and the scopes its keys
// are bound in.
fn sections() -> Vec<Section> {
    fn section<T: ?Sized>(
        register: impl FnOnce(&mut Keys<T>),
    ) -> Vec<(Vec<UserEvent>, &'static str)> {
        let mut keys = Keys::all();
        register(&mut keys);
        keys.list().help()
    }
    use Scope::*;
    vec![
        ("everywhere", &[Global], section(App::register_app_keys)),
        ("typing a search", &[Global], section(register_typing_keys)),
        ("keys list", &[Global], section(HelpView::register_keys)),
        (
            "commit list",
            &[CommitList],
            section(ListView::register_keys),
        ),
        (
            "commit details",
            &[Details, DetailsPane],
            section(DetailView::register_keys),
        ),
        ("refs", &[Sidebar], section(App::register_sidebar_keys)),
        (
            "local changes",
            &[LocalChanges, LocalChangesDiff],
            section(LocalChangesState::register_keys),
        ),
        (
            "blame",
            &[FileHistory, FileHistoryPane],
            section(BlameView::register_keys),
        ),
        (
            "timeline",
            &[FileHistory, FileHistoryPane],
            section(TimelineView::register_keys),
        ),
        (
            "command log",
            &[Global],
            section(CommandLogState::register_keys),
        ),
        ("git popups", &[Dialog], section(GitDialog::register_keys)),
    ]
}

#[cfg(test)]
mod tests {
    use ratatui::{
        crossterm::event::{KeyCode, KeyModifiers},
        style::Modifier,
    };

    use super::*;
    use crate::event::EventController;

    // The keys list over a panel whose actions are rebasing and checking out, which has no key.
    fn list(ec: &EventController) -> HelpView {
        let mut keys = Keys::<()>::all();
        keys.add(&[UserEvent::Rebase], "rebase", "Rebase onto the commit");
        keys.add(&[UserEvent::Checkout], "checkout", "Check out the commit");
        let ctx = crate::test_support::ui::test_ctx();
        HelpView::new(ctx, ec.sender(), &keys.list(), Scope::CommitList)
    }

    fn type_text(help: &mut HelpView, text: &str) {
        for c in text.chars() {
            help.type_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        help.type_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    fn runs(ec: &EventController) -> Vec<UserEvent> {
        std::iter::from_fn(|| ec.try_recv())
            .filter_map(|event| match event {
                AppEvent::RunAction(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_runs_the_actions_of_the_panel_filtered() {
        let ec = EventController::without_terminal();
        let mut help = list(&ec);
        // the panel's first, with their keys as bound there
        assert_eq!(help.rows[0].keys, "r");
        assert_eq!(
            help.rows[0].place,
            Place::Here(Kind::Branch, UserEvent::Rebase)
        );
        // under the heading of their kind, which isn't selected
        let heading = Shown::Heading("Branches, tags and remotes".into());
        assert_eq!(help.shown[..2], [heading, Shown::Action(0)]);
        help.handle_event(UserEvent::Confirm);
        assert_eq!(runs(&ec), [UserEvent::Rebase]);

        // an action with no key is listed and runs too
        assert_eq!(help.rows[1].keys, "");
        help.handle_event(UserEvent::Search);
        assert!(help.is_typing());
        type_text(&mut help, "Check out the commit");
        assert!(!help.is_typing());
        // once: the other panels checking out a commit say the same
        assert_eq!(help.shown.len(), 2);
        help.handle_event(UserEvent::Confirm);
        assert_eq!(runs(&ec), [UserEvent::Checkout]);

        // the other panels' actions are listed, not run
        help.handle_event(UserEvent::Cancel);
        help.handle_event(UserEvent::Search);
        type_text(&mut help, "Squash the picked");
        assert_eq!(
            help.shown[0],
            Shown::Heading("Elsewhere: commit list".into())
        );
        let [_, Shown::Action(row)] = help.shown[..] else {
            panic!("{:?}", help.shown);
        };
        let row = &help.rows[row];
        assert_eq!(row.place, Place::Elsewhere("commit list"));
        assert_eq!(row.keys, "s");
        assert!(!help.keys().takes(UserEvent::Confirm));
        help.handle_event(UserEvent::Confirm);
        assert_eq!(runs(&ec), []);

        // esc clears the filter, then closes
        help.handle_event(UserEvent::Cancel);
        assert!(help.filter.is_none());
        help.handle_event(UserEvent::Cancel);
        assert!(matches!(ec.try_recv(), Some(AppEvent::CloseOverlay)));
    }

    // Every way of moving lands on an action, never on a heading, and reaches them all.
    #[test]
    fn test_moving_skips_the_headings() {
        use UserEvent::*;
        let ec = EventController::without_terminal();
        let mut help = list(&ec);
        let backend = ratatui::backend::TestBackend::new(60, 12);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut press = |help: &mut HelpView, event| {
            terminal.draw(|f| help.render(f, f.area())).unwrap();
            help.handle_event(event);
            let line = &help.shown[help.cursor.selected()];
            assert!(matches!(line, Shown::Action(_)), "{event:?}: {line:?}");
            help.cursor.selected()
        };
        let last = help.shown.len() - 1;
        for [forth, back] in [
            [NavigateDown, NavigateUp],
            [HalfPageDown, HalfPageUp],
            [PageDown, PageUp],
            [ScrollDown, ScrollUp],
            [GoToBottom, GoToTop],
        ] {
            let mut furthest = 0;
            (0..=last).for_each(|_| furthest = press(&mut help, forth));
            assert!(furthest >= last - 10, "{forth:?} stops at {furthest}");
            (0..=last).for_each(|_| furthest = press(&mut help, back));
            assert!(furthest <= 10, "{back:?} stops at {furthest}");
        }
        press(&mut help, GoToTop);
        let mut selected = vec![help.cursor.selected()];
        (1..help.rows.len()).for_each(|_| selected.push(press(&mut help, NavigateDown)));
        selected.dedup();
        assert_eq!(selected.len(), help.rows.len());
    }

    // More keys than their column holds go on under them, the descriptions all in one column.
    #[test]
    fn test_long_keys_leave_the_descriptions_aligned() {
        assert_eq!(key_lines("/"), ["/"]);
        assert_eq!(key_lines("ctrl-d/ctrl-u"), ["ctrl-d/ctrl-u"]);
        let ec = EventController::without_terminal();
        let mut help = list(&ec);
        // the only match, so its second line ends the list
        help.handle_event(UserEvent::Search);
        type_text(&mut help, "Focus the panel beside");
        let backend = ratatui::backend::TestBackend::new(60, 10);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let frame = terminal.draw(|f| help.render(f, f.area())).unwrap();
        let row = |y| -> String { (0..60).map(|x| frame.buffer[(x, y)].symbol()).collect() };
        assert!(
            row(2).starts_with("│▌  ctrl-h/ctrl-l/  Focus"),
            "{}",
            row(2)
        );
        assert!(
            row(3).starts_with("│▌  ctrl-k/ctrl-j   the focused one "),
            "{}",
            row(3)
        );
        for event in [UserEvent::NavigateDown, UserEvent::GoToBottom] {
            help.handle_event(event);
            assert!(matches!(
                help.shown[help.cursor.selected()],
                Shown::Action(_)
            ));
        }
    }

    // What an action does is told whole, wrapped under itself; the action selected stays so when
    // the width changes, and its lines are one row for the mouse.
    #[test]
    fn test_long_descriptions_wrap() {
        let ec = EventController::without_terminal();
        let mut help = list(&ec);
        help.handle_event(UserEvent::NavigateDown);
        let mut draw = |width| -> String {
            let backend = ratatui::backend::TestBackend::new(width, 12);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let frame = terminal.draw(|f| help.render(f, f.area())).unwrap();
            let buf = frame.buffer;
            let row = |y| -> String { (0..width).map(|x| buf[(x, y)].symbol()).collect() };
            (0..12).map(|y| row(y) + "\n").collect()
        };
        let wide = draw(60);
        assert!(
            wide.contains("▌                  Check out the commit"),
            "{wide}"
        );
        let narrow = draw(34);
        let lines: Vec<&str> = narrow.lines().collect();
        let at = lines.iter().position(|l| l.contains("Check out")).unwrap();
        assert!(
            lines[at].starts_with('│') && lines[at].contains('▌'),
            "{narrow}"
        );
        assert!(lines[at + 1].contains("commit"), "{narrow}");
        assert!(lines[at + 1].contains('▌'), "{narrow}");
        let hit = help.ctx.layout.borrow().hit(5, at as u16 + 1).unwrap();
        assert_eq!(hit.row, Some(help.cursor.selected()));
    }

    #[test]
    fn test_draws_in_a_narrow_terminal() {
        let ec = EventController::without_terminal();
        let mut help = list(&ec);
        for (width, height) in [(1, 1), (12, 10), (3, 40)] {
            let backend = ratatui::backend::TestBackend::new(width, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| help.render(f, f.area())).unwrap();
        }
    }

    #[test]
    fn test_every_bound_key_is_registered() {
        // a key no part of the app registers would never work, see `App::dispatch`, and the keys
        // list wouldn't list it
        let registered: Vec<UserEvent> = sections()
            .into_iter()
            .flat_map(|(_, _, helps)| helps.into_iter().flat_map(|(events, _)| events))
            .collect();
        for event in crate::keybind::KeyBind::new(None).bound_events() {
            assert!(
                registered.contains(&event),
                "{event:?} is registered nowhere"
            );
        }
    }

    #[test]
    fn test_keys_look_like_everywhere() {
        // like the status bar's hints and the keys popup: in the key style
        let ec = EventController::without_terminal();
        let mut help = list(&ec);
        let theme = help.ctx.color_theme.clone();
        let backend = ratatui::backend::TestBackend::new(60, 10);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let frame = terminal.draw(|f| help.render(f, f.area())).unwrap();
        let buf = frame.buffer;
        let key = (0..buf.area.width)
            .map(|x| &buf[(x, 2)])
            .find(|cell| cell.symbol() == "r")
            .unwrap();
        assert_eq!(key.fg, theme.accent_fg);
        // under its heading, whose rule spans the list, the next kind after an empty line
        let row = |y| -> String { (0..60).map(|x| buf[(x, y)].symbol()).collect() };
        assert!(
            row(1).starts_with("│ Branches, tags and remotes ─"),
            "{}",
            row(1)
        );
        assert!(row(1).contains("─── "), "{}", row(1));
        assert!(
            row(2).starts_with("│▌  r               Rebase"),
            "{}",
            row(2)
        );
        assert!(row(4).starts_with("│    "), "{}", row(4));
        assert!(row(5).starts_with("│ Elsewhere: "), "{}", row(5));
        assert!(key.modifier.contains(Modifier::BOLD));
        // no key is written like a config key, "<ctrl-x>"
        assert!(help.rows.iter().all(|row| !row.keys.contains('<')));
    }
}
