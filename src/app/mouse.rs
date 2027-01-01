// The mouse: what is clicked, dragged and scrolled, and the menu it opens.

use super::*;

impl App<'_> {
    // The mouse: a border pressed is dragged, as drawn in the last frame; else what it does, see
    // `handle_gesture`.
    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) {
        // what it points at may move once the keys waiting act, see `Kept`
        if !self.shell.app_status.kept.is_empty() {
            return;
        }
        let (x, y) = (mouse.column, mouse.row);
        let over = self.shell.dialog.is_some() || self.shell.menu.is_some();
        if self.drag_thumb(mouse, over) {
            return;
        }
        let mut layout = self.ctx.layout.borrow_mut();
        // what is drawn on a border, like the tabs of the details, takes the click; a popup or the
        // menu takes the mouse, no border moving under it, but one opening during a drag ends it
        let border = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                !over && layout.hit(x, y).is_none_or(|hit| hit.border) && layout.press(x, y)
            }
            MouseEventKind::Drag(MouseButton::Left) => !over && layout.drag_to(x, y),
            MouseEventKind::Up(MouseButton::Left) => layout.release(),
            _ => false,
        };
        drop(layout);
        if border {
            // a click on a border focuses its panel, as on any border; a drag only resizes
            match mouse.kind {
                MouseEventKind::Down(_) => self.shell.press = Some(Press::Border(Cell { x, y })),
                MouseEventKind::Up(_) => {
                    if let Some(Press::Border(at)) = self.shell.press.take() {
                        if !self.click_message(at) && self.end_typing() {
                            self.point(at, OnPicks::Keep);
                        }
                    }
                }
                _ => self.shell.press = None,
            }
            return;
        }
        let Some(gesture) = self.shell.pointer.gesture(mouse, (self.ctx.now)()) else {
            return;
        };
        let (Gesture::Click(at) | Gesture::DoubleClick(at)) = gesture else {
            return self.handle_gesture(gesture);
        };
        let button = matches!(
            self.ctx
                .layout
                .borrow()
                .hit(at.x, at.y)
                .map(|hit| hit.target),
            Some(Target::Close(_) | Target::CommitButton | Target::AmendCheck)
        );
        let (dialog, menu) = (self.shell.dialog.is_some(), self.shell.menu.is_some());
        self.handle_gesture(gesture);
        // a click on a button, or closing the popup or the menu, changes what is under it: a second
        // one there soon after does nothing, rather than act on what shows there next
        let closed = (dialog && self.shell.dialog.is_none()) || (menu && self.shell.menu.is_none());
        if button || closed {
            self.shell.pointer.clicked_button();
        }
    }

    // A scrollbar's thumb pressed focuses its panel, then dragged scrolls it as the wheel does, by
    // the rows the thumb moved over; returns whether the mouse was on one.
    // A press ends the drag before, whose release may not have come, outside the terminal; a popup
    // or the menu opening during the drag ends it, as it does a border's.
    pub(super) fn drag_thumb(&mut self, mouse: MouseEvent, over: bool) -> bool {
        let (x, y) = (mouse.column, mouse.row);
        let thumb = |press: Option<Press>| matches!(press, Some(Press::Thumb(_)));
        if matches!(mouse.kind, MouseEventKind::Down(_)) || (over && thumb(self.shell.press)) {
            self.shell.press = None;
        }
        let thumb = thumb(self.shell.press);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if !over => {
                let Some(thumb) = self.ctx.layout.borrow().thumb(x, y) else {
                    return false;
                };
                if !self.end_typing() {
                    return true;
                }
                self.point(Cell { x, y }, OnPicks::Keep);
                let shown = thumb.offset;
                self.shell.press = Some(Press::Thumb(ThumbDrag {
                    thumb,
                    from: y,
                    shown,
                }));
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(Press::Thumb(drag)) = self.shell.press.as_mut() else {
                    return false;
                };
                let offset = drag.thumb.offset_moved(y as isize - drag.from as isize);
                let rows = offset as isize - drag.shown as isize;
                drag.shown = offset;
                if rows != 0 {
                    self.run_event(UserEvent::Wheel(rows));
                }
                true
            }
            // a drag of rows ends in `handle_gesture`
            MouseEventKind::Up(MouseButton::Left) if thumb => {
                self.shell.press = None;
                true
            }
            _ => false,
        }
    }

    // What the mouse does, as the keys would on what it points at, see `Gesture`: with a popup
    // open, only a click on it, and the wheel on its files; while typing, a click only ends it, as
    // esc does.
    pub(super) fn handle_gesture(&mut self, gesture: Gesture) {
        use UserEvent::*;
        if self.shell.dialog.is_some() {
            match gesture {
                Gesture::Click(at) | Gesture::DoubleClick(at) => self.click_dialog(at),
                Gesture::Wheel { at, toward } => self.wheel_dialog(at, toward),
                _ => {}
            }
            return;
        }
        if self.shell.menu.is_some() {
            self.menu_gesture(gesture);
            return;
        }
        if self.drag_message(gesture) {
            return;
        }
        if self.is_typing() {
            let message = self.view.is_typing_message();
            // in the commit message, a click on it types there
            if let Gesture::Click(at) | Gesture::DoubleClick(at) = gesture {
                if message && self.click_message(at) {
                    return;
                }
            }
            if matches!(
                gesture,
                Gesture::Wheel { .. }
                    | Gesture::Hover(_)
                    | Gesture::DragTo(_)
                    | Gesture::DragEnd(_)
            ) {
                return;
            }
            if !self.end_typing() {
                return;
            }
        }
        // on empty space a click only focuses; on nothing, it is no first click of a double click
        let on_row = |hit: Option<Hit>| hit.is_some_and(|hit| hit.row.is_some());
        match gesture {
            Gesture::Click(at) | Gesture::DoubleClick(at)
                if self.click_message(at) || self.click_button(at) => {}
            Gesture::Click(at) => {
                let hit = self.point(at, OnPicks::Keep);
                if hit.is_none() {
                    self.shell.pointer.cancel();
                }
                if hit.is_some_and(|hit| hit.target == Target::Commits && hit.row.is_some()) {
                    self.click_commit();
                } else if on_row(hit) && !hit.is_some_and(|hit| hit.target.enter_leaves()) {
                    self.run_event(Confirm);
                    // the focus stays on the panel clicked, where Enter would leave it: a file's
                    // diff shows beside it, a ref's commit on the graph; Enter goes there
                    if let Some(hit) = hit {
                        self.point_hit(hit, OnPicks::Keep);
                    }
                }
            }
            Gesture::DoubleClick(at) => {
                let hit = self.point(at, OnPicks::ClearUnlessPicked);
                if on_row(hit) {
                    let leaves = hit.is_some_and(|hit| hit.target.enter_leaves());
                    self.run_event(if leaves { Confirm } else { Select });
                }
            }
            // v v on the row, which toggles its pick
            Gesture::CtrlClick(at) => {
                if on_row(self.point(at, OnPicks::Keep)) {
                    self.run_event(ToggleSelect);
                    self.run_event(ToggleSelect);
                }
            }
            Gesture::RightClick(at) => {
                if self.point(at, OnPicks::ClearUnlessPicked).is_some() {
                    self.open_menu(at);
                }
            }
            // v where pressed, moving with the pointer, v where released
            Gesture::DragStart { from, to } => {
                let hit = self.point(from, OnPicks::StartRange);
                let rows = hit.filter(|hit| hit.row.is_some()).map(|hit| hit.target);
                self.shell.press = rows.map(Press::Rows);
                if rows.is_some() && !self.picking() {
                    self.run_event(ToggleSelect);
                }
                self.drag_to(to);
            }
            Gesture::DragTo(at) => self.drag_to(at),
            Gesture::DragEnd(at) => {
                self.drag_to(at);
                if matches!(self.shell.press.take(), Some(Press::Rows(_))) && self.picking() {
                    self.run_event(ToggleSelect);
                }
            }
            Gesture::Wheel { at, toward } => {
                let hit = self.ctx.layout.borrow().hit(at.x, at.y);
                // the pages and the tabs have no selection to move
                let bar = |target| {
                    matches!(
                        target,
                        Target::LocalChangesPage
                            | Target::GraphPage
                            | Target::DetailTab(_)
                            | Target::RefsTab(_)
                    )
                };
                let hit = hit.filter(|hit| !bar(hit.target));
                let hit = hit.map(|hit| Hit { row: None, ..hit });
                if hit.is_some_and(|hit| self.point_hit(hit, OnPicks::Keep)) {
                    let rows = crate::widget::style::WHEEL_ROWS as isize;
                    self.run_event(Wheel(toward.signed(rows)));
                }
            }
            Gesture::Hover(_) => {}
        }
    }

    // Runs the button at `at`: an [x] closes what it is on, [Commit] commits as its key, unless
    // there is nothing to, the amend checkbox toggles amending as its key; returns whether a button
    // is there.
    fn click_button(&mut self, at: Cell) -> bool {
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        match hit.map(|hit| hit.target) {
            Some(Target::Close(Closes::Details)) => self.ec.send(AppEvent::CloseDetail),
            Some(Target::Close(Closes::Window)) => self.shell.overlay = None,
            Some(Target::Close(Closes::KeysPopup)) => self.shell.keys_popup = false,
            Some(Target::Close(Closes::BranchOnly)) => self.ec.send(AppEvent::ShowAllCommits),
            Some(Target::CommitButton) => {
                if self.view.can_commit() {
                    self.run_event(UserEvent::Commit);
                }
            }
            Some(Target::AmendCheck) => self.run_event(UserEvent::ToggleAmend),
            _ => return false,
        }
        true
    }

    // A click on a commit shows its details below the list (over a diff, see `park_compare`), as
    // Enter does, but the focus stays on the list, as on any panel clicked; the details open from
    // an event Enter sends, which would focus them after the click.
    fn click_commit(&mut self) {
        match self.view {
            // at once, to focus the list after
            View::List(_) => self.open_detail(DetailTab::Info),
            _ => self.run_event(UserEvent::Confirm),
        }
        if let View::Detail(view) = &mut self.view {
            view.focus_list();
        }
    }

    // Types in the box of the commit message at `at`, its border included, as space does there, the
    // caret where clicked on its text; returns whether one is there.
    fn click_message(&mut self, at: Cell) -> bool {
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        let message = |hit: &Hit| matches!(hit.target, Target::Commit(_));
        let Some(hit) = hit.filter(message) else {
            return false;
        };
        if self.point_hit(hit, OnPicks::Keep) {
            if let View::LocalChanges(view) = &mut self.view {
                view.state.click_message(at.x, at.y);
            }
            self.run_event(UserEvent::Select);
        }
        true
    }

    // A drag from the commit message selects its text, which is copied once released and stays
    // selected, to type over or delete; returns whether the gesture is part of one.
    pub(super) fn drag_message(&mut self, gesture: Gesture) -> bool {
        let dragging = matches!(self.shell.press, Some(Press::Message));
        let to = match gesture {
            Gesture::DragStart { from, to } if self.click_message(from) => {
                self.shell.press = Some(Press::Message);
                to
            }
            Gesture::DragTo(to) | Gesture::DragEnd(to) if dragging => to,
            _ => return false,
        };
        let View::LocalChanges(view) = &mut self.view else {
            return true;
        };
        view.state.drag_message(to.x, to.y);
        if let Gesture::DragEnd(_) = gesture {
            self.shell.press = None;
            if let Some(text) = view.state.selected_message() {
                self.copy_to_clipboard("selected text".into(), text);
            }
        }
        true
    }

    // Opens the menu of the actions of the focused panel at `at`, as the status bar lists them but
    // the moves; none when nothing works there.
    fn open_menu(&mut self, at: Cell) {
        let scope = self.current_scope();
        let entries = self
            .panel_keys()
            .menu_hints()
            .into_iter()
            .filter(|(events, _)| !left_out_of_menu(events[0]))
            // in the sidebar, this branch only of the row, the current branch's being no row's
            .filter(|(events, _)| {
                events[0] != UserEvent::ActiveBranchOnly || !self.shell.sidebar_focused()
            })
            .map(|(events, action)| MenuEntry {
                event: events[0],
                label: KeyLabel::new(self.ctx.short_keys(scope, &events), action),
            })
            .chain(self.sidebar_remote_entries(scope))
            .collect();
        self.shell.menu = ActionMenu::new(entries, at);
        self.ec.set_hover(self.shell.menu.is_some());
    }

    // What a key or the mouse did in the menu: closed it, or runs an action where the focus is.
    pub(super) fn end_menu(&mut self, outcome: MenuOutcome) {
        if outcome == MenuOutcome::Stay {
            return;
        }
        self.shell.menu = None;
        self.ec.set_hover(false);
        if outcome == MenuOutcome::Quit {
            self.ec.send(AppEvent::Quit);
        }
        if let MenuOutcome::Run(event) = outcome {
            self.run_event(event);
            // no second press of its key to wait for
            if let Some(popup) = self.shell.dialog.as_mut() {
                popup.reveal = None;
            }
        }
    }

    // The mouse while the menu is open: hovering selects an entry, a click runs it; a click
    // outside closes it, and a right click there opens it there.
    fn menu_gesture(&mut self, gesture: Gesture) {
        let Some(menu) = self.shell.menu.as_mut() else {
            return;
        };
        let ctx = self.ctx.clone();
        let row = |at: Cell| {
            let hit = ctx.layout.borrow().hit(at.x, at.y);
            hit.filter(|hit| hit.target == Target::Menu)
                .map(|hit| hit.row)
        };
        let outcome = match gesture {
            Gesture::Hover(at) => {
                if let Some(Some(row)) = row(at) {
                    menu.select(row);
                }
                MenuOutcome::Stay
            }
            Gesture::Wheel { toward, .. } => menu.handle_key(match toward {
                Toward::Next => UserEvent::NavigateDown,
                Toward::Previous => UserEvent::NavigateUp,
            }),
            Gesture::DragTo(_) | Gesture::DragEnd(_) => MenuOutcome::Stay,
            Gesture::Click(at) | Gesture::DoubleClick(at) if row(at).is_some() => {
                match row(at).flatten().and_then(|row| menu.event(row)) {
                    Some(event) => MenuOutcome::Run(event),
                    None => MenuOutcome::Stay,
                }
            }
            _ => MenuOutcome::Close,
        };
        self.end_menu(outcome);
        if let Gesture::RightClick(at) = gesture {
            if row(at).is_none() {
                self.handle_gesture(gesture);
            }
        }
    }

    // Focuses the panel at `at` as drawn in the last frame and selects its row there; returns
    // what is there, None where nothing takes a click.
    pub(super) fn point(&mut self, at: Cell, picks: OnPicks) -> Option<Hit> {
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        if picks == OnPicks::ClearUnlessPicked {
            self.clear_picks_off(hit.map(|hit| hit.target));
        }
        let hit = hit?;
        self.point_hit(hit, picks).then_some(hit)
    }

    // Clears the picks of every panel but the one of `target`, clicked (None, off them all), whose
    // own `point` keeps those clicked on, see `OnPicks`: a click anywhere off the picks clears them.
    // A diff open stays, its commits or refs no longer picked; a window over the page takes the
    // clicks, the page's picks staying under it, see `point_hit`.
    pub(super) fn clear_picks_off(&mut self, target: Option<Target>) {
        match &mut self.shell.overlay {
            Some(Overlay::File(window)) => return window.clear_picks_off(target),
            Some(_) => return,
            None => {}
        }
        if target != Some(Target::Sidebar) {
            self.shell.sidebar.clear_picks();
        }
        self.view.clear_picks_off(target);
    }

    fn point_hit(&mut self, hit: Hit, picks: OnPicks) -> bool {
        if hit.target == Target::Covered {
            return false;
        }
        // the pages, as the key switching them
        let page = match hit.target {
            Target::LocalChangesPage => Some(true),
            Target::GraphPage => Some(false),
            _ => None,
        };
        if let Some(local_changes) = page {
            if local_changes == matches!(self.view, View::LocalChanges(_)) {
                return true;
            }
            self.run_event(UserEvent::SwitchPage);
            return true;
        }
        // a window over the page takes the clicks on it
        match self.shell.overlay.as_mut() {
            Some(Overlay::File(window)) => {
                return window.point(hit.target, hit.row, picks);
            }
            Some(Overlay::Help(help)) => return help.point(hit.target, hit.row),
            Some(Overlay::CommandLog(state)) => return state.point(hit.target, hit.row),
            None => {}
        }
        if let Target::RefsTab(section) = hit.target {
            self.focus_sidebar();
            self.shell.sidebar.open_section(section);
            self.show_sidebar_selection();
            return true;
        }
        if hit.target != Target::Sidebar {
            let pointed = self.view.point(hit.target, hit.row, picks);
            if pointed {
                self.blur_sidebar();
            }
            return pointed;
        }
        self.focus_sidebar();
        self.shell.sidebar.point(hit.row, picks);
        if hit.row.is_some() {
            self.show_sidebar_selection();
        }
        true
    }

    // The row of the panel being dragged in at `at`; elsewhere the drag picks nothing more.
    fn drag_to(&mut self, at: Cell) {
        let Some(Press::Rows(target)) = self.shell.press else {
            return;
        };
        let hit = self.ctx.layout.borrow().hit(at.x, at.y);
        if let Some(hit) = hit.filter(|hit| hit.target == target && hit.row.is_some()) {
            self.point_hit(hit, OnPicks::Keep);
        }
    }

    // Whether the focused list is picking from where a visual selection started.
    fn picking(&self) -> bool {
        match &self.shell.overlay {
            Some(Overlay::File(window)) => window.is_visual(),
            Some(_) => false,
            None if self.shell.sidebar_focused() => self.shell.sidebar.is_visual(),
            None => self.view.is_visual(),
        }
    }
}
