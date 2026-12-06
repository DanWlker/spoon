// The conflict panel of the local changes page, shown beside the files in place of the diff of a
// conflicted file: its sides, and the side or the tool to resolve it with.

use super::*;
use crate::widget::style::ScrollState;

// The choices of the conflict panel: a side to keep, or a tool to resolve the conflicts with; once
// resolved by hand, staging it, or the editor again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictItem {
    Existing,
    Incoming,
    MergeTool,
    Editor,
    Stage,
}

impl ConflictItem {
    // The item selected on going into the panel of `view`.
    pub(super) fn first(view: &ConflictView) -> Self {
        match view {
            ConflictView::Sides(_) => ConflictItem::Existing,
            ConflictView::ResolvedByHand => ConflictItem::Stage,
        }
    }

    // Whether the panel of `view` offers it: the sides and the merge tool while there are sides,
    // staging once resolved by hand, and the editor where there is a file to open.
    fn offered(self, view: &ConflictView) -> bool {
        use ConflictItem::*;
        match self {
            Existing | Incoming | MergeTool => view.sides().is_some(),
            Stage => view.sides().is_none(),
            Editor => view.editable(),
        }
    }
}

// Shown beside the files instead of the diff of a conflicted file: its two sides, and the choice
// selected while the panel has the focus, always one the view offers, see `set_item`.
#[derive(Debug)]
pub(super) struct ConflictPanel {
    pub(super) view: ConflictView,
    item: ConflictItem,
}

impl ConflictPanel {
    pub(super) fn new(view: ConflictView, item: ConflictItem) -> Self {
        let mut panel = ConflictPanel {
            item: ConflictItem::first(&view),
            view,
        };
        panel.set_item(item);
        panel
    }

    pub(super) fn item(&self) -> ConflictItem {
        self.item
    }

    // Selects `item`, or the first item when the view doesn't offer it, like an item kept across a
    // reload that found the file resolved by hand meanwhile: a side kept then would undo the edit.
    pub(super) fn set_item(&mut self, item: ConflictItem) {
        self.item = match item.offered(&self.view) {
            true => item,
            false => ConflictItem::first(&self.view),
        };
    }
}

impl<'a> LocalChangesState<'a> {
    pub fn is_conflict_focused(&self) -> bool {
        self.focus() == Focus::Side && self.conflict().is_some()
    }

    // Moves between the sides (side by side) and the tools below them.
    pub fn move_conflict_item(&mut self, direction: Direction) {
        use ConflictItem::*;
        let Some(panel) = self.conflict_mut() else {
            return;
        };
        let next = match (panel.item, direction) {
            (Existing, Direction::Right) => Incoming,
            (Incoming, Direction::Left) => Existing,
            (Existing | Incoming, Direction::Down) => MergeTool,
            (MergeTool | Stage, Direction::Down) => Editor,
            (Editor, Direction::Up) if panel.view.sides().is_none() => Stage,
            (Editor, Direction::Up) => MergeTool,
            (MergeTool, Direction::Up) => Existing,
            (item, _) => item,
        };
        // no file to open for a symlink or a submodule, see `ConflictSides::editable`
        if next.offered(&panel.view) {
            panel.set_item(next);
        }
    }

    pub(super) fn activate_conflict_item(&mut self, item: ConflictItem) -> Result<(), String> {
        let Some(path) = self.selected_path() else {
            return Ok(());
        };
        let side = match item {
            ConflictItem::Existing => ConflictSide::Ours,
            ConflictItem::Incoming => ConflictSide::Theirs,
            ConflictItem::MergeTool => {
                self.request = Some(Request::External(ExternalRequest::MergeTool(path)));
                return Ok(());
            }
            ConflictItem::Editor => {
                let path = crate::git::work_path(self.repository.path(), &path);
                self.request = Some(Request::External(ExternalRequest::Editor(vec![path], None)));
                return Ok(());
            }
            ConflictItem::Stage => {
                self.chosen = Focus::Files;
                // markers may have come back since it loaded
                let stage = move |tree: &WorkTree| {
                    tree.check_resolved(&[&path])?;
                    tree.stage_paths(&[&path])
                };
                return self.change_files(stage, AfterChange::Nothing);
            }
        };
        self.chosen = Focus::Files;
        // like staging, see `change_files`
        let resolve = move |tree: &WorkTree| tree.resolve_conflict(&path, side);
        self.change_files(resolve, AfterChange::Nothing)
    }

    // The two sides of the selected file, when it is conflicted: loading on another thread with
    // `tx`, as a big file takes a while, else right away.
    pub(super) fn load_conflict(&self, tx: Option<&Sender>) -> Option<Beside<'a>> {
        let file = self.selected_conflict()?;
        let work = ConflictView::load_work(self.repository, &file.path);
        Some(match tx {
            // stopped once moved past, see `Job::read`
            Some(tx) => {
                Beside::ConflictLoading(Job::read(tx.clone(), work), ConflictItem::Existing)
            }
            None => Beside::Conflict(ConflictPanel::new(
                work(&Cancel::default()),
                ConflictItem::Existing,
            )),
        })
    }

    // The selected file, when it is conflicted.
    pub(super) fn selected_conflict(&self) -> Option<&LocalChangeFile> {
        self.selected_row()
            .and_then(FileTreeRow::file_index)
            .and_then(|i| self.files().get(i))
            .filter(|f| f.status == LocalChangeStatus::Conflicted)
    }

    // Shows the conflict loading, waiting for it: before a key acts on it.
    pub(super) fn wait_conflict(&mut self) {
        self.beside = match std::mem::replace(&mut self.beside, Beside::Diff) {
            Beside::ConflictLoading(job, item) => {
                Beside::Conflict(ConflictPanel::new(job.wait(), item))
            }
            beside => beside,
        };
    }

    // Shows the conflict loading once loaded.
    pub(super) fn poll_conflict(&mut self) {
        if let Beside::ConflictLoading(job, item) = &self.beside {
            if let Some(view) = job.try_take() {
                self.beside = Beside::Conflict(ConflictPanel::new(view, *item));
            }
        }
    }

    // The conflict shown beside the files, see `Beside`.
    pub(super) fn conflict(&self) -> Option<&ConflictPanel> {
        match &self.beside {
            Beside::Conflict(conflict) => Some(conflict),
            _ => None,
        }
    }

    pub(super) fn conflict_mut(&mut self) -> Option<&mut ConflictPanel> {
        match &mut self.beside {
            Beside::Conflict(conflict) => Some(conflict),
            _ => None,
        }
    }
}

impl LocalChangesPanel<'_> {
    pub(super) fn render_conflict(
        &self,
        state: &mut LocalChangesState,
        area: Rect,
        buf: &mut Buffer,
    ) {
        let theme = &self.ctx.color_theme;
        let path = state.selected_path().unwrap_or_default();
        let loading = match &state.beside {
            Beside::ConflictLoading(job, _) => loading_note(Some(job.started())),
            _ => None,
        };
        let focused = self.focused && state.is_conflict_focused();
        // like every panel's, the badge after the name
        let conflicted = badge(" conflicted ", theme.status_error_fg, theme);
        let title = badged_panel_title(&path, conflicted, loading, focused, theme);
        let inner = render_panel(buf, area, title, focused, theme);
        // its sides once loaded
        let Beside::Conflict(conflict) = &state.beside else {
            return;
        };

        // the sides to pick from, side by side over half the height (the common ancestor between
        // them when the markers have it), then what Enter does, then the tools with a line between
        // each, all centered vertically
        let [sides_area, hint_area, tools_area] = Layout::vertical([
            Constraint::Percentage(50),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .flex(Flex::Center)
        .areas(inner);
        let selected_item =
            (self.focused && state.is_conflict_focused()).then_some(conflict.item());
        let view = &conflict.view;
        let focused = |item| selected_item == Some(item);
        let (ours_name, theirs_name) = side_names(state.repository.operation_in_progress());

        match view.sides() {
            // nothing to show of its sides: said in their place, at the bottom of their half, like
            // every panel's placeholder
            None => {
                let [_, note_area] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)])
                    .areas(sides_area);
                Paragraph::new(placeholder("No conflict markers left", theme))
                    .centered()
                    .render(note_area, buf);
            }
            Some(conflict) => {
                let names = (ours_name, theirs_name);
                let scroll = state.pane.scroll_state();
                self.render_sides(conflict, names, scroll, sides_area, &focused, buf);
            }
        }

        // what the select key, space, does on the item selected, and enter on none, named as they
        // are bound, at the start of the hint
        let key = |event| {
            let keys = (self.ctx.keybind).short_keys(crate::keybind::Scope::LocalChanges, &[event]);
            let mut chars = keys.chars();
            let first = chars.next().map(|c| c.to_ascii_uppercase());
            first.into_iter().chain(chars).collect::<String>()
        };
        let select = key(UserEvent::Select);
        let resolved = view.sides().is_none();
        let hint = match selected_item {
            Some(ConflictItem::Existing) => {
                format!("{select} keeps {ours_name} for the whole file, and stages it")
            }
            Some(ConflictItem::Incoming) => {
                format!("{select} keeps {theirs_name} for the whole file, and stages it")
            }
            Some(ConflictItem::MergeTool) => {
                format!("{select} resolves the conflicts in the merge tool")
            }
            Some(ConflictItem::Editor) if resolved => {
                format!("{select} opens the file in the editor")
            }
            Some(ConflictItem::Editor) => {
                format!(
                    "{select} opens the file to edit the markers, then stage it once none is left"
                )
            }
            Some(ConflictItem::Stage) => {
                format!("{select} stages it, marking the conflict resolved")
            }
            None if resolved => format!(
                "{} to stage it, or to open it in the editor",
                key(UserEvent::Confirm)
            ),
            None => format!(
                "{} to keep a side for the whole file, or to resolve it in a tool",
                key(UserEvent::Confirm)
            ),
        };
        Paragraph::new(Line::raw(hint).fg(theme.muted_fg))
            .centered()
            .render(hint_area, buf);

        let tool = match &self.ctx.core_config.git.merge_tool {
            Some(tool) => format!("  Edit in merge tool ({tool})  "),
            None => "  Edit in merge tool  ".to_string(),
        };
        let editor = view
            .editable()
            .then(|| (ConflictItem::Editor, "  Open in editor  ".into()));
        let first = match resolved {
            true => (ConflictItem::Stage, "  Stage it  ".to_string()),
            false => (ConflictItem::MergeTool, tool),
        };
        let tools = std::iter::once(first).chain(editor);
        for (i, (item, text)) in tools.enumerate() {
            let width = (text.chars().count() as u16).min(tools_area.width);
            // centered under the sides
            let x = tools_area.x + (tools_area.width - width) / 2;
            let tool_area = Rect::new(x, tools_area.y + 2 * i as u16, width, 1);
            if tool_area.y >= tools_area.bottom() {
                break;
            }
            let mut layout = self.ctx.layout.borrow_mut();
            layout.record(Target::Conflict(item), tool_area, RowMap::One);
            drop(layout);
            // buttons, the focused one filled
            let style = if focused(item) {
                Style::default()
                    .bg(theme.accent_fg)
                    .fg(theme.accent_text_fg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.fg).bg(theme.divider_fg)
            };
            Paragraph::new(Line::styled(text, style)).render(tool_area, buf);
        }
    }

    // The sides to pick from, side by side in `area`, the common ancestor between them when the
    // markers have it, scrolled together by `scroll`; named `names`, see `side_names`.
    fn render_sides(
        &self,
        conflict: &ConflictSides,
        (ours_name, theirs_name): (&'static str, &'static str),
        scroll: &mut ScrollState,
        area: Rect,
        focused: &dyn Fn(ConflictItem) -> bool,
        buf: &mut Buffer,
    ) {
        let theme = &self.ctx.color_theme;
        let empty = String::new();
        let mut sides = vec![(
            Some(ConflictItem::Existing),
            ours_name,
            &conflict.ours_label,
            &conflict.ours,
        )];
        if let Some(base) = &conflict.base {
            sides.push((None, "Base", &empty, base));
        }
        sides.push((
            Some(ConflictItem::Incoming),
            theirs_name,
            &conflict.theirs_label,
            &conflict.theirs,
        ));
        let side_areas = Layout::horizontal(vec![Constraint::Fill(1); sides.len()]).split(area);
        let number_width = conflict.last_number().map_or(0, |n| n.to_string().len());
        let longest = conflict.ours.len().max(conflict.theirs.len());
        let scrolloff = self.ctx.ui_config.common.scrolloff as usize;
        let mut height = 0;
        for ((item, name, label, rows), side_area) in sides.into_iter().zip(side_areas.iter()) {
            let is_focused = item.is_some_and(focused);
            // the name git put on the markers, like "HEAD"
            let note = (!label.is_empty()).then(|| label.clone());
            let title = panel_title(name, note, is_focused, theme);
            let content_area = render_panel(buf, *side_area, title, is_focused, theme);
            if let Some(item) = item {
                let mut layout = self.ctx.layout.borrow_mut();
                layout.record(Target::Conflict(item), *side_area, RowMap::One);
            }
            height = content_area.height as usize;
            let range = scroll.fit(longest, height, scrolloff);
            let thumb =
                render_panel_scrollbar(buf, *side_area, longest, range.start, is_focused, theme);
            if let Some(item) = item {
                let mut layout = self.ctx.layout.borrow_mut();
                layout.record_thumb(Target::Conflict(item), thumb);
            }
            let lines: Vec<Line> = rows
                .iter()
                .skip(range.start)
                .take(height)
                .map(|row| {
                    let fg = match row.kind {
                        RowKind::Header | RowKind::Context => theme.muted_fg,
                        RowKind::Kept => theme.fg,
                        RowKind::Changed => theme.detail_file_change_add_fg,
                        RowKind::Padding => return Line::from(filler(content_area.width, theme)),
                    };
                    let number = match row.number {
                        _ if number_width == 0 => String::new(),
                        Some(n) => format!("{n:>number_width$} "),
                        None => " ".repeat(number_width + 1),
                    };
                    Line::from(vec![
                        Span::raw(number).fg(theme.muted_fg),
                        Span::raw(row.text.clone()).fg(fg),
                    ])
                })
                .collect();
            Paragraph::new(lines).render(content_area, buf);
        }
        scroll.height = height;
    }
}
