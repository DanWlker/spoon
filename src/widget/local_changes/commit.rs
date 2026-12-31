// The commit section of the local changes page: the message box, committing and amending, and
// going on with an operation in progress, like a rebase or a merge.

use super::*;
use crate::{color::ColorTheme, git::Progress};

// The commit section's contents, kept across refreshes.
#[derive(Debug, Default, Clone)]
pub struct CommitDraft {
    // the first line of the message, and the rest after a blank line
    pub(super) summary: TextArea,
    pub(super) description: TextArea,
    pub(super) amend: Option<Amend>,
    // the message put in the message box, see `prepare_message`
    pub(super) prepared: Prepared,
    // files conflicted when the changes last loaded, see `offer_resolved_commit`
    pub(super) conflicted: bool,
}

// The message the message box starts from, as the box holds it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum Prepared {
    #[default]
    None,
    // git's, for the operation in progress or a squash merge
    ByGit(String),
    // `commit.template`, to be typed over: git refuses to commit it as it is; `hints` are its
    // comment lines, left out of the message
    Template {
        message: String,
        hints: Vec<String>,
    },
}

// Amending the commit after `base`, the parent of HEAD: the staged section is compared to it
// instead of HEAD, so it shows the changes of the commit being amended together with what is staged.
#[derive(Debug, Clone)]
pub(super) struct Amend {
    pub(super) base: String,
    // HEAD when amending started: once it moves, the amend was of another commit
    pub(super) head: CommitHash,
    // the message typed before amending, restored when amending is turned off
    pub(super) message_before: (TextArea, TextArea),
    pub(super) of: AmendOf,
}

// What is amended: the last commit, or the one a rebase stopped at to edit, amending turned off
// when the rebase goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AmendOf {
    LastCommit,
    EditStop,
}

impl CommitDraft {
    // Amends the commit after `base`, its `message` in place of the typed one.
    pub(super) fn start_amend(
        &mut self,
        base: String,
        head: CommitHash,
        message: &str,
        of: AmendOf,
    ) {
        let message_before = (self.summary.clone(), self.description.clone());
        self.amend = Some(Amend {
            base,
            head,
            message_before,
            of,
        });
        self.set_message(message);
    }

    // Stops amending, the typed message back.
    pub(super) fn stop_amend(&mut self) {
        if let Some(amend) = self.amend.take() {
            (self.summary, self.description) = amend.message_before;
        }
    }

    pub(super) fn amend_base(&self) -> Option<&str> {
        self.amend.as_ref().map(|amend| amend.base.as_str())
    }

    // The summary, then the description after a blank line, without the hints of the template.
    pub(super) fn message(&self) -> String {
        let hints = match &self.prepared {
            // the message of a commit amended is no template typed over
            Prepared::Template { hints, .. } if self.amend.is_none() => &hints[..],
            _ => &[],
        };
        let typed = |text: &TextArea| {
            let text = text.text();
            let lines = text
                .lines()
                .filter(|l| !hints.iter().any(|h| h == l.trim_end()));
            lines.collect::<Vec<_>>().join("\n")
        };
        let summary = typed(&self.summary).trim().to_string();
        let mut description = typed(&self.description).trim_end().to_string();
        if !hints.is_empty() {
            description = description.trim_start_matches('\n').to_string();
        }
        if description.trim().is_empty() {
            summary
        } else {
            format!("{summary}\n\n{description}")
        }
    }

    // Whether the box holds what it was prepared with, or nothing.
    fn is_unedited(&self) -> bool {
        let message = self.message();
        self.is_empty()
            || match &self.prepared {
                Prepared::None => false,
                Prepared::ByGit(prepared) => *prepared == message,
                Prepared::Template {
                    message: prepared, ..
                } => *prepared == message,
            }
    }

    // Whether there is no message of the user's or of git's yet, only the template, if any: typing
    // starts then rather than committing.
    pub(super) fn is_untyped(&self) -> bool {
        self.is_unedited() && !matches!(self.prepared, Prepared::ByGit(_))
    }

    // The message typed, to keep over quitting: not one prepared, which it is again, nor that of the
    // commit amended.
    pub fn typed_message(mut self) -> Option<String> {
        self.stop_amend();
        (!self.is_unedited())
            .then(|| self.message())
            .filter(|message| !message.is_empty())
    }

    // Splits `message` into its first line and the rest, without the blank lines between.
    pub(super) fn set_message(&mut self, message: &str) {
        let (summary, description) = message
            .trim()
            .split_once('\n')
            .unwrap_or((message.trim(), ""));
        self.summary = TextArea::new(summary);
        self.description = TextArea::new(description.trim_start_matches('\n'));
    }

    pub(super) fn is_empty(&self) -> bool {
        self.summary.is_empty() && self.description.is_empty()
    }

    pub(super) fn field_mut(&mut self, field: CommitField) -> &mut TextArea {
        match field {
            CommitField::Summary => &mut self.summary,
            CommitField::Description => &mut self.description,
        }
    }
}

impl LocalChangesState<'_> {
    // Focuses the commit section, typing the message right away when there is none yet.
    pub fn focus_commit(&mut self) {
        self.focus_files();
        self.chosen = if self.draft.is_untyped() {
            Focus::Typing(CommitField::Summary)
        } else {
            Focus::Commit(CommitField::Summary)
        };
    }

    // A rebase stopped to edit a commit, which committing amends before going on, see
    // `sync_amend`.
    pub(super) fn editing_commit(&self) -> bool {
        self.draft
            .amend
            .as_ref()
            .is_some_and(|amend| amend.of == AmendOf::EditStop)
    }

    // The box selected in the commit section, while it has the focus.
    pub(super) fn commit_field(&self) -> Option<CommitField> {
        match self.focus() {
            Focus::Commit(field) | Focus::Typing(field) => Some(field),
            _ => None,
        }
    }

    // Handles a key typed into the commit message: Esc stops editing, Tab and Shift-Tab switch
    // between the summary and the description, Enter in the one-line summary goes on below.
    pub fn handle_text_key(&mut self, key: KeyEvent) {
        let Focus::Typing(field) = self.focus() else {
            return;
        };
        if matches!(key.code, KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab)
            || (key.code, field) == (KeyCode::Enter, CommitField::Summary)
        {
            // leaving the box
            self.draft.field_mut(field).deselect();
        }
        match (key.code, field) {
            (KeyCode::Esc, _) => self.chosen = Focus::Commit(field),
            (KeyCode::Tab | KeyCode::BackTab, CommitField::Summary)
            | (KeyCode::Enter, CommitField::Summary) => {
                self.chosen = Focus::Typing(CommitField::Description);
            }
            (KeyCode::Tab | KeyCode::BackTab, CommitField::Description) => {
                self.chosen = Focus::Typing(CommitField::Summary);
            }
            (_, field) => self.draft.field_mut(field).handle_key(key),
        }
    }

    // The mouse clicked the cell (`x`, `y`) of the message box selected, moving the caret there.
    pub fn click_message(&mut self, x: u16, y: u16) {
        self.draft.summary.deselect();
        self.draft.description.deselect();
        if let Some(field) = self.commit_field() {
            self.draft.field_mut(field).click(x, y);
        }
    }

    // The mouse dragged from the text clicked to the cell (`x`, `y`), selecting up to there.
    pub fn drag_message(&mut self, x: u16, y: u16) {
        if let Some(field) = self.commit_field() {
            self.draft.field_mut(field).drag_to(x, y);
        }
    }

    // The text selected in the message box typed in.
    pub fn selected_message(&self) -> Option<String> {
        match self.commit_field()? {
            CommitField::Summary => self.draft.summary.selected(),
            CommitField::Description => self.draft.description.selected(),
        }
    }

    pub fn is_commit_focused(&self) -> bool {
        matches!(self.focus(), Focus::Commit(_) | Focus::Typing(_))
    }

    // Asks to confirm the commit (which also finishes a merge, cherry-pick or revert, or goes on with
    // the rebase it stopped in), or starts typing the message when there is none yet.
    pub fn commit(&mut self) -> Result<(), String> {
        if self.draft.summary.text().trim().is_empty() || self.draft.is_untyped() {
            self.focus_files();
            self.chosen = Focus::Typing(CommitField::Summary);
            return Ok(());
        }
        self.request_commit()
    }

    // Focuses the commit section and starts typing in the selected box, the summary when it
    // didn't have the focus.
    pub fn edit_message(&mut self) {
        let field = self.commit_field().unwrap_or_default();
        self.focus_files();
        self.chosen = Focus::Typing(field);
    }

    // Asks to confirm the commit, showing what it will be: the branch, the message and the files.
    pub(super) fn request_commit(&mut self) -> Result<(), String> {
        self.check_commit()?;
        let branch = self.repository.current_branch();
        let kind = match (&self.draft.amend, self.repository.operation_in_progress()) {
            // HEAD is the commit being edited, on no branch while rebasing
            (Some(amend), _) if amend.of == AmendOf::EditStop => CommitKind::AmendEditStop {
                commit: self
                    .repository
                    .head_commit()
                    .unwrap_or_else(|| "HEAD".into()),
            },
            (Some(_), _) => CommitKind::AmendLast { branch },
            (None, finishing) => CommitKind::New { branch, finishing },
        };
        let message = self.draft.message();
        let (subject, description) = message.split_once('\n').unwrap_or((&message, ""));
        let subject = subject.to_string();
        let body = description.trim().lines().map(String::from).collect();
        let files = self.changes.staged.clone();
        // amending a commit a rebase stopped at was warned about when it started
        let pushed = matches!(kind, CommitKind::AmendLast { .. })
            .then(|| self.repository.upstream_containing("HEAD"))
            .flatten();
        let preview = CommitPreview {
            kind,
            subject,
            body,
            files,
            base: self.draft.amend_base().map(String::from),
        };
        let dialog = GitDialog::commit(preview, self.commit_task()?).pushed(pushed);
        self.request = Some(Request::Dialog(dialog));
        Ok(())
    }

    // Whether there is something to commit; the message isn't empty, see `commit`.
    pub(super) fn check_commit(&self) -> Result<(), String> {
        let amend = self.draft.amend.is_some();
        // a merge can be committed without changes, when its resolution keeps one side
        if !amend
            && self.changes.staged.is_empty()
            && self.repository.operation_in_progress().is_none()
        {
            let nothing = "Nothing staged to commit";
            let key =
                (self.ctx).short_keys(crate::keybind::Scope::LocalChanges, &[UserEvent::Select]);
            return Err(match self.changes.unstaged.is_empty() || key.is_empty() {
                true => nothing.into(),
                false => format!("{nothing}, stage a file with {key}"),
            });
        }
        Ok(())
    }

    // Asks for confirmation to abort the operation in progress; its key works only then.
    pub fn request_abort(&mut self) {
        if let Some(operation) = self.repository.operation_in_progress() {
            self.request = Some(Request::Dialog(GitDialog::abort(operation)));
        }
    }

    // Goes on with the rebase in progress, the other operations being finished by committing; its
    // key works only then.
    pub fn continue_rebase(&mut self) {
        let Some(operation) = self.continuing_operation() else {
            return;
        };
        let name = operation.name();
        self.request = Some(Request::Task(GitTask {
            commands: self
                .repository
                .continue_args(operation)
                .into_iter()
                .collect(),
            running: format!("Continuing the {name}"),
            done: format!("Continued the {name}"),
            ..Default::default()
        }));
    }

    // Asks for confirmation to skip the commit the rebase, cherry-pick or revert stopped at; its
    // key works only then, a merge having no commit to skip.
    pub fn request_skip(&mut self) {
        if let Some(operation) = self.skippable_operation() {
            self.request = Some(Request::Dialog(GitDialog::skip(operation)));
        }
    }

    pub(super) fn skippable_operation(&self) -> Option<Operation> {
        self.repository
            .operation_in_progress()
            .filter(|operation| *operation != Operation::Merge)
    }

    // Fills the message box with git's message for the operation in progress, or for a squash merge,
    // else with the template of the config, and again when that message changes, as at the next stop
    // of a rebase or cherry-pick continued outside the app; a box edited or cleared since keeps what was typed. The message goes once the
    // operation is over, unless it was edited.
    pub(super) fn prepare_message(&mut self) {
        let message = match self.repository.operation_in_progress() {
            Some(_) => self.repository.prepared_message(),
            None => self.repository.squash_message(),
        };
        let mut fresh = CommitDraft::default();
        match (message, self.repository.commit_template()) {
            (Some(message), _) => {
                fresh.set_message(&message);
                fresh.prepared = Prepared::ByGit(fresh.message());
            }
            (None, Some(CommitTemplate { message, hints })) => {
                // its first line is the summary's, blank in one starting with its hints
                let (summary, description) = message.split_once('\n').unwrap_or((message, ""));
                fresh.summary = TextArea::new(summary);
                fresh.description = TextArea::new(description.trim_matches('\n'));
                let hints = hints.clone();
                let message = String::new();
                fresh.prepared = Prepared::Template { message, hints };
                // as the box holds it, to compare with what it holds
                let held = fresh.message();
                if let Prepared::Template { message, .. } = &mut fresh.prepared {
                    *message = held;
                }
            }
            (None, None) => {}
        }
        if fresh.prepared == self.draft.prepared {
            return;
        }
        if self.draft.is_unedited() {
            self.draft.summary = fresh.summary;
            self.draft.description = fresh.description;
        }
        self.draft.prepared = fresh.prepared;
    }

    // Once the last conflict of a rebase stop is resolved, in the app or outside, offers the commit
    // going on with it, like lazygit; git's message gone means the rebase went on to another stop,
    // like `m s` to one to edit, which has nothing resolved to commit.
    pub(super) fn offer_resolved_commit(&mut self) {
        let conflicted = self.changes.has_conflicts();
        let resolved = std::mem::replace(&mut self.draft.conflicted, conflicted) && !conflicted;
        if resolved
            && self.repository.operation_in_progress() == Some(Operation::Rebase)
            && self.repository.prepared_message().is_some()
            && self.request.is_none()
            && !self.is_editing()
            && !self.changes.staged.is_empty()
            && !self.draft.summary.text().trim().is_empty()
        {
            // can't fail: an operation is in progress, see `check_commit`
            let _ = self.request_commit();
        }
    }

    // The rebase in progress, which goes on without committing, see `continue_rebase`.
    pub(super) fn continuing_operation(&self) -> Option<Operation> {
        self.repository
            .operation_in_progress()
            .filter(|o| o.continues_without_commit())
    }

    // Commits the staged changes with the typed message, amending HEAD while amend is checked, then
    // goes on with the rebase, cherry-pick or revert it concludes a stop of; the app runs it and
    // clears the message once the commit is made.
    pub(super) fn commit_task(&self) -> Result<GitTask, String> {
        self.check_commit()?;
        let amend = self.draft.amend.is_some();
        // the message is read from stdin so no editor is opened
        let mut commit = GitCommand::Commit.args(["--quiet", "--file=-"]);
        if amend {
            commit.args.push("--amend".into());
        }
        let continued = self
            .repository
            .operation_in_progress()
            .and_then(|operation| self.repository.continue_args(operation));
        let (running, done) = if amend {
            ("Amending the last commit", "Amended the last commit")
        } else {
            ("Committing", "Committed")
        };
        Ok(GitTask {
            commands: std::iter::once(commit).chain(continued).collect(),
            input: Some(self.draft.message()),
            running: running.into(),
            done: done.into(),
            // a commit made since the last reload isn't the one amended
            verify: self
                .draft
                .amend
                .iter()
                .map(|amend| ("HEAD".into(), amend.head.clone()))
                .collect(),
            ..Default::default()
        })
    }

    // Empties the message box and stops amending, once the commit is made.
    pub fn clear_draft(&mut self) {
        self.draft = CommitDraft::default();
    }

    // Whether amending can be turned on or off, see `toggle_amend`: during an operation only off;
    // a commit being edited stays amended.
    pub fn can_toggle_amend(&self) -> bool {
        !self.editing_commit()
            && (self.repository.operation_in_progress().is_none() || self.draft.amend.is_some())
    }

    // Turning amend on shows the changes of HEAD in the staged section, combined with what is staged,
    // and the HEAD message in place of the typed one. Turning it off restores both.
    pub fn toggle_amend(&mut self) -> Result<(), String> {
        if self.editing_commit() {
            return Err("The commit being edited is amended; C aborts the rebase".into());
        }
        if let Some(operation) = self
            .repository
            .operation_in_progress()
            .filter(|_| self.draft.amend.is_none())
        {
            // HEAD is the commit before the operation, amending it would mix the two up
            return Err(format!("Cannot amend during a {}", operation.name()));
        }
        if self.draft.amend.is_some() {
            self.draft.stop_amend();
        } else {
            let base = self.repository.amend_base()?;
            let message = self.repository.head_commit_message()?;
            let head = self.repository.head_commit().ok_or("No commit to amend")?;
            self.draft
                .start_amend(base, head, &message, AmendOf::LastCommit);
        }
        self.reload();
        Ok(())
    }

    // Turns amending on, if it isn't, focusing the commit section with the message of the commit.
    pub fn start_amend(&mut self) -> Result<(), String> {
        if self.draft.amend.is_none() {
            self.toggle_amend()?;
        }
        self.focus_commit();
        Ok(())
    }

    // A rebase stopped to edit a commit turns amending on, with the message of that commit, and
    // amending goes off again once the rebase goes on or is aborted, or once HEAD moves, by a
    // checkout or a commit made outside the app.
    pub(super) fn sync_amend(&mut self) {
        let head = self.repository.head_commit();
        let moved = self
            .draft
            .amend
            .as_ref()
            .is_some_and(|amend| Some(&amend.head) != head.as_ref());
        if moved {
            self.draft.stop_amend();
        }
        let stopped = self.repository.operation_in_progress() == Some(Operation::Rebase)
            && self.repository.rebase_stopped_to_edit();
        let changed = moved
            | if stopped && !self.editing_commit() {
                match (
                    self.repository.amend_base(),
                    self.repository.head_commit_message(),
                    head,
                ) {
                    // amending the last commit before, it's the commit stopped at now
                    (Ok(base), Ok(message), Some(head)) => {
                        self.draft.stop_amend();
                        self.draft
                            .start_amend(base, head, &message, AmendOf::EditStop);
                        true
                    }
                    _ => false,
                }
            } else if !stopped && self.editing_commit() {
                self.draft.stop_amend();
                true
            } else {
                false
            };
        // the staged section shows the last commit, or no longer
        if changed {
            self.reload();
        }
    }
}

// The characters of a commit's summary, warning past the 50 usual, and more past the 72 the tools
// showing it cut it at; empty without one.
fn summary_count(summary: &str, theme: &ColorTheme) -> Span<'static> {
    let (text, color) = match summary.trim().chars().count() {
        0 => return Span::raw(""),
        count @ 1..=50 => (format!(" {count} "), theme.muted_fg),
        count @ 51..=72 => (format!(" {count}/50 "), theme.status_warn_fg),
        count => (format!(" {count}/72 "), theme.status_error_fg),
    };
    Span::raw(text).fg(color)
}

impl LocalChangesPanel<'_> {
    pub(super) fn render_commit(&self, state: &LocalChangesState, area: Rect, buf: &mut Buffer) {
        let theme = &self.ctx.color_theme;
        let focused = self.focused && state.is_commit_focused();
        // amending and rebasing have no controls of their own, the title shows them
        let amending = state.draft.amend.is_some().then_some("amending");
        let doing = state
            .repository
            .operation_in_progress()
            .map(|operation| match operation {
                Operation::Rebase => match state.repository.rebase_progress() {
                    Some(Progress { step, steps }) => format!("rebasing {step} of {steps}"),
                    None => "rebasing".into(),
                },
                Operation::Merge => "merging".into(),
                Operation::CherryPick => "cherry-picking".into(),
                Operation::Revert => "reverting".into(),
            });
        let warnings: Vec<&str> = amending.into_iter().chain(doing.as_deref()).collect();
        let title = |label: &str| warned_panel_title(label, &warnings, [], focused, theme);
        // where the commit goes, when it fits whole between the corners; on no branch, as in a
        // rebase, nowhere to name
        let title = (state.repository.current_branch())
            .map(|branch| title(&format!("[3] Commit to {branch}")))
            .filter(|title| title.width() + 2 <= area.width.into())
            .unwrap_or_else(|| title("[3] Commit"));
        let text_area = render_panel(buf, area, title, focused, theme);
        // a click anywhere on the panel types in it: in the summary down to its row, else in the
        // description, when it shows
        let top = match text_area.height {
            0..=2 => area.height,
            _ => text_area.y + 1 - area.y,
        };
        let [summary, description] =
            Layout::vertical([Constraint::Length(top), Constraint::Min(0)]).areas(area);
        let mut layout = self.ctx.layout.borrow_mut();
        layout.frame(Target::Commit(CommitField::Summary), summary);
        layout.frame(Target::Commit(CommitField::Description), description);
        drop(layout);
        self.render_message(state, text_area, buf);
        // for the mouse, as the commit key; dimmed with nothing to commit
        let style = if state.can_commit() {
            Style::default().fg(theme.accent_fg).bold()
        } else {
            Style::default().fg(theme.muted_fg)
        };
        let button = render_border_buttons(buf, area, &[("[Commit]", style)], theme);
        let mut layout = self.ctx.layout.borrow_mut();
        for at in &button {
            layout.record(Target::CommitButton, *at, RowMap::One);
        }
        // at the bottom left, as the amend key; dimmed where it can't toggle
        const AMEND: &str = "Amend";
        let width = 4 + AMEND.len() as u16;
        let fits = button
            .first()
            .is_some_and(|at| area.x.saturating_add(3 + width) < at.x);
        if fits {
            let label = match state.can_toggle_amend() {
                true => Style::default().fg(theme.fg),
                false => Style::default().fg(theme.muted_fg),
            };
            let mark = check_mark(state.draft.amend.is_some(), label, theme);
            let line = Line::from(vec![
                Span::raw(" "),
                mark,
                Span::styled(AMEND, label),
                Span::raw(" "),
            ]);
            let y = area.bottom() - 1;
            buf.set_line(area.x + 1, y, &line, width + 2);
            layout.record(
                Target::AmendCheck,
                Rect::new(area.x + 2, y, width, 1),
                RowMap::One,
            );
        }
    }

    // The summary, a line, then the description, each with its placeholder while empty; the bar
    // beside the box selected.
    pub(super) fn render_message(&self, state: &LocalChangesState, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let theme = &self.ctx.color_theme;
        let [summary_area, divider_area, description_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(area);
        let selected = state.commit_field();
        let editing = state.is_editing();
        let boxes = [
            (
                CommitField::Summary,
                &state.draft.summary,
                "Summary",
                summary_area,
            ),
            (
                CommitField::Description,
                &state.draft.description,
                "Description",
                description_area,
            ),
        ];
        for (field, text, empty, box_area) in boxes {
            let mut layout = self.ctx.layout.borrow_mut();
            layout.record(Target::Commit(field), box_area, RowMap::None);
            drop(layout);
            let typing = editing && selected == Some(field);
            if text.is_empty() && !typing {
                placeholder(empty, theme).render(box_area, buf);
            } else {
                let caret = if typing { Caret::Shown } else { Caret::Hidden };
                // the one-line summary scrolls sideways, the description wraps
                let lines = match field {
                    CommitField::Summary => Lines::Scrolled,
                    CommitField::Description => Lines::Wrapped,
                };
                let style = Style::default().fg(theme.fg);
                let selected = Style::default().bg(theme.list_selected_bg);
                text.render(box_area, buf, style, selected, caret, lines);
            }
            let focused = self.focused && state.is_commit_focused();
            if focused && selected == Some(field) && box_area.height > 0 && area.x > 0 {
                mark_selected_bar(buf, area.x - 1, box_area.y, true, theme);
            }
        }
        divider(divider_area.width as usize, theme).render(divider_area, buf);
        let count = summary_count(&state.draft.summary.text(), theme);
        let width = count.width() as u16;
        // a cell of the line after it
        if width > 0 && width < divider_area.width {
            let x = divider_area.right() - width - 1;
            let at = Rect::new(x, divider_area.y, width, 1).intersection(divider_area);
            count.render(at, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_summary_count_warns_past_the_usual_lengths() {
        let theme = ColorTheme::default();
        let count = |length: usize| {
            let count = summary_count(&"é".repeat(length), &theme);
            (count.content.trim().to_string(), count.style.fg)
        };
        let (quiet, warn, error) = (theme.muted_fg, theme.status_warn_fg, theme.status_error_fg);
        assert_eq!(count(0).0, "");
        assert_eq!(count(50), ("50".into(), Some(quiet)));
        assert_eq!(count(51), ("51/50".into(), Some(warn)));
        assert_eq!(count(72), ("72/50".into(), Some(warn)));
        assert_eq!(count(73), ("73/72".into(), Some(error)));
    }
}
