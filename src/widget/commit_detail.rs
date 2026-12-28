use std::rc::Rc;

use jiff::ZonedDateTime;
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::Line,
    widgets::{Block, Padding, Paragraph, StatefulWidget, Widget},
};
use rustc_hash::FxHashMap;

use crate::{
    context::AppContext,
    git::{Commit, FileChange, Head, Ref, Tracking},
    layout::Target,
    widget::{
        commit_list::{refs_spans, CommitInfo},
        style::{change_span, divider, render_scrollbar, tabs_shown, ScrollState},
    },
};

pub struct CommitDetail<'a> {
    commit: &'a Commit,
    changes: &'a [FileChange],
    refs: &'a Vec<Ref>,
    head: &'a Head,
    tracking: &'a FxHashMap<String, Tracking>,
    // the details have the focus, the scrollbar in the accent's color
    focused: bool,
    ctx: Rc<AppContext>,
}

impl<'a> CommitDetail<'a> {
    pub fn new(
        commit: &'a Commit,
        changes: &'a [FileChange],
        refs: &'a Vec<Ref>,
        head: &'a Head,
        tracking: &'a FxHashMap<String, Tracking>,
        focused: bool,
        ctx: Rc<AppContext>,
    ) -> Self {
        Self {
            commit,
            changes,
            refs,
            head,
            tracking,
            focused,
            ctx,
        }
    }
}

impl StatefulWidget for CommitDetail<'_> {
    type State = ScrollState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        let [labels_area, value_area] =
            Layout::horizontal([Constraint::Length(12), Constraint::Min(0)]).areas(area);

        let (mut label_lines, mut value_lines) = self.contents(area);

        // the changed files, which can be 100k, are made only for the rows shown
        let head = value_lines.len();
        let total = head + self.changes.len();
        let shown = state.fit(total, area.height as usize, 0);
        // on the right border, like the diffs'
        let border = Rect::new(area.right(), area.y, 1, area.height);
        let theme = &self.ctx.color_theme;
        let thumb = render_scrollbar(buf, border, total, state.offset, self.focused, theme);
        self.ctx
            .layout
            .borrow_mut()
            .record_thumb(Target::Info, thumb);

        label_lines = label_lines.into_iter().skip(state.offset).collect();
        value_lines = value_lines.into_iter().skip(state.offset).collect();
        let changes = shown.start.saturating_sub(head)..shown.end.saturating_sub(head);
        value_lines.extend(self.changes_lines(changes));

        let style = Style::default().fg(self.ctx.color_theme.fg);
        Paragraph::new(label_lines)
            .style(style)
            .block(Block::default().padding(Padding::left(1)))
            .render(labels_area, buf);
        Paragraph::new(value_lines)
            .style(style)
            .block(Block::default().padding(Padding::horizontal(1)))
            .render(value_area, buf);
    }
}

impl CommitDetail<'_> {
    fn contents(&self, area: Rect) -> (Vec<Line<'_>>, Vec<Line<'_>>) {
        let mut label_lines: Vec<Line> = Vec::new();
        let mut value_lines: Vec<Line> = Vec::new();

        let commit = self.commit;
        label_lines.push(Line::from("   Author: ").fg(self.ctx.color_theme.detail_label_fg));
        label_lines.push(Line::default());
        value_lines.extend(self.author_committer_lines(
            &commit.author_name,
            &commit.author_email,
            &commit.author_date,
        ));

        if is_author_committer_different(commit) {
            label_lines.push(Line::from("Committer: ").fg(self.ctx.color_theme.detail_label_fg));
            label_lines.push(Line::default());
            value_lines.extend(self.author_committer_lines(
                &commit.committer_name,
                &commit.committer_email,
                &commit.committer_date,
            ));
        }

        label_lines.push(Line::from("      SHA: ").fg(self.ctx.color_theme.detail_label_fg));
        value_lines.push(self.sha_line());

        if !commit.parent_commit_hashes.is_empty() {
            label_lines.push(Line::from("  Parents: ").fg(self.ctx.color_theme.detail_label_fg));
            value_lines.push(self.parents_line());
        }

        if !self.refs.is_empty() || self.detached_here() {
            label_lines.push(Line::from("     Refs: ").fg(self.ctx.color_theme.detail_label_fg));
            value_lines.push(self.refs_line());
        }

        let divider = || Line::from(divider(area.width as usize, &self.ctx.color_theme));
        value_lines.push(divider());
        // the values' column: right of the labels, inside its padding
        let width = area.width.saturating_sub(12 + 2) as usize;
        value_lines.extend(self.commit_message_lines(width));
        value_lines.push(divider());

        (label_lines, value_lines)
    }

    fn author_committer_lines<'a>(
        &'a self,
        name: &'a str,
        email: &'a str,
        date: &'a ZonedDateTime,
    ) -> Vec<Line<'a>> {
        let detail = &self.ctx.ui_config.detail;
        let date_str = crate::widget::commit_list::format_date_as(
            date,
            &detail.date_format,
            detail.date_local,
        );
        vec![
            Line::from(vec![
                tabs_shown(name).fg(self.ctx.color_theme.detail_name_fg),
                " <".into(),
                tabs_shown(email).fg(self.ctx.color_theme.detail_email_fg),
                "> ".into(),
            ]),
            Line::from(date_str.fg(self.ctx.color_theme.detail_date_fg)),
        ]
    }

    fn sha_line(&self) -> Line<'_> {
        Line::from(
            self.commit
                .commit_hash
                .as_str()
                .fg(self.ctx.color_theme.detail_hash_fg),
        )
    }

    fn parents_line(&self) -> Line<'_> {
        let parents = self.commit.parent_commit_hashes.iter();
        let short: Vec<&str> = parents.map(|hash| hash.as_short_hash()).collect();
        Line::from(short.join(" ").fg(self.ctx.color_theme.detail_hash_fg))
    }

    // The labels of the commit list.
    fn refs_line(&self) -> Line<'_> {
        let info = CommitInfo::new(self.commit, self.refs.iter().collect(), self.tracking, true);
        let options = self.ctx.search_options.get();
        Line::from(refs_spans(
            &info,
            None,
            options,
            self.head,
            &self.ctx.color_theme,
        ))
    }

    fn detached_here(&self) -> bool {
        matches!(self.head, Head::Detached { target } if *target == self.commit.commit_hash)
    }

    // The subject and body, each line broken at spaces where it can to fit `width`, else anywhere.
    fn commit_message_lines(&self, width: usize) -> Vec<Line<'_>> {
        let wrapped = |text: &str| -> Vec<String> {
            textwrap::wrap(&tabs_shown(text), width.max(1))
                .into_iter()
                .map(String::from)
                .collect()
        };
        let mut lines: Vec<Line> = wrapped(&self.commit.subject)
            .into_iter()
            .map(|l| Line::from(l).bold())
            .collect();

        if self.commit.body.is_empty() {
            return lines;
        }

        lines.push(Line::default());
        lines.extend(self.commit.body.lines().flat_map(wrapped).map(Line::raw));

        lines
    }

    // The lines of the changed files in `range`.
    fn changes_lines(&self, range: std::ops::Range<usize>) -> Vec<Line<'_>> {
        self.changes
            .get(range.start.min(self.changes.len())..range.end.min(self.changes.len()))
            .unwrap_or_default()
            .iter()
            .map(|c| {
                let path = match c {
                    FileChange::Add { path }
                    | FileChange::Modify { path }
                    | FileChange::Delete { path } => tabs_shown(path).into_owned(),
                    FileChange::Move { from, to } => {
                        tabs_shown(&format!("{from} -> {to}")).into_owned()
                    }
                };
                let symbol = change_span(c.symbol(), &self.ctx.color_theme);
                Line::from(vec![symbol, " ".into(), path.into()])
            })
            .collect()
    }
}

fn is_author_committer_different(commit: &Commit) -> bool {
    commit.author_name != commit.committer_name
        || commit.author_email != commit.committer_email
        || commit.author_date != commit.committer_date
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;
    use rstest::rstest;

    use super::*;
    use crate::test_support::ui::{column_of, find_row, row_text, test_ctx};

    #[test]
    fn test_long_details_scrollbar_on_the_border() {
        let body: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();
        let commit = Commit {
            body: body.join("\n"),
            ..Default::default()
        };
        let tracking = FxHashMap::default();
        // the border right of the details
        let area = Rect::new(0, 0, 60, 10);
        let mut buf = Buffer::empty(Rect::new(0, 0, 61, 10));
        CommitDetail::new(
            &commit,
            &[],
            &vec![],
            &Head::None,
            &tracking,
            true,
            test_ctx(),
        )
        .render(area, &mut buf, &mut ScrollState::default());
        let border: String = (0..10).map(|y| buf[(60, y)].symbol()).collect();
        assert!(border.contains('█'), "{border:?}");
    }

    #[test]
    fn test_long_message_lines_wrap() {
        let commit = Commit {
            subject: "the subject that is long".into(),
            body: "a body line that is long too".into(),
            ..Default::default()
        };
        let tracking = FxHashMap::default();
        // 12 columns of labels and 2 of padding leave the message 12
        let area = Rect::new(0, 0, 26, 12);
        // the border right of the details
        let mut buf = Buffer::empty(Rect::new(0, 0, 27, 12));
        CommitDetail::new(
            &commit,
            &[],
            &vec![],
            &Head::None,
            &tracking,
            true,
            test_ctx(),
        )
        .render(area, &mut buf, &mut ScrollState::default());
        let rows: Vec<String> = (0..12).map(|y| row_text(&buf, y)).collect();
        let message: Vec<&str> = rows.iter().map(|r| r[13..].trim_end()).collect();
        for words in [
            "the subject",
            "that is long",
            "a body line",
            "that is long",
            "too",
        ] {
            assert!(message.contains(&words), "{words:?} in {rows:#?}");
        }
    }

    // The changed files are made for the rows shown alone: scrolled, they are those at the
    // offset, after the commit's own rows.
    #[test]
    fn test_changed_files_scrolled() {
        let commit = Commit::default();
        let changes: Vec<FileChange> = (0..100)
            .map(|i| FileChange::Add {
                path: format!("f{i}"),
            })
            .collect();
        let tracking = FxHashMap::default();
        let area = Rect::new(0, 0, 40, 12);
        let draw = |state: &mut ScrollState| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 41, 12));
            CommitDetail::new(
                &commit,
                &changes,
                &vec![],
                &Head::None,
                &tracking,
                true,
                test_ctx(),
            )
            .render(area, &mut buf, state);
            buf
        };
        let mut state = ScrollState::default();
        let buf = draw(&mut state);
        find_row(&buf, " f0");
        state.offset = 1000;
        let buf = draw(&mut state);
        assert!(row_text(&buf, 11).contains("f99"), "{}", row_text(&buf, 11));
        assert!(row_text(&buf, 10).contains("f98"), "{}", row_text(&buf, 10));
    }

    #[test]
    fn test_refs_look_like_the_commit_list() {
        let commit = Commit::default();
        let target = commit.commit_hash.clone();
        let refs = vec![
            Ref::Branch {
                name: "main".into(),
                target: target.clone(),
            },
            Ref::RemoteBranch {
                name: "fork/main".into(),
                target: target.clone(),
            },
            Ref::Tag {
                name: "v1".into(),
                target: target.clone(),
            },
            Ref::Stash {
                name: "stash@{0}".into(),
                message: "wip".into(),
                target,
            },
        ];
        let tracking = FxHashMap::default();
        let ctx = test_ctx();
        let area = Rect::new(0, 0, 100, 20);
        let mut detail = Buffer::empty(area);
        CommitDetail::new(
            &commit,
            &[],
            &refs,
            &Head::None,
            &tracking,
            true,
            ctx.clone(),
        )
        .render(area, &mut detail, &mut ScrollState::default());

        // the labels as the commit list draws them, cell for cell
        let info = CommitInfo::new(&commit, refs.iter().collect(), &tracking, true);
        let spans = refs_spans(
            &info,
            None,
            ctx.search_options.get(),
            &Head::None,
            &ctx.color_theme,
        );
        let mut list = Buffer::empty(Rect::new(0, 0, 100, 1));
        Line::from(spans).render(list.area, &mut list);
        let width = list
            .content()
            .iter()
            .rposition(|c| c.symbol() != " ")
            .unwrap() as u16
            + 1;
        let y = find_row(&detail, "v1");
        let x = column_of(&detail, y, &row_text(&list, 0)[..6]);
        for i in 0..width {
            let (shown, expected) = (&detail[(x + i, y)], &list[(i, 0)]);
            // the text color of a blank between labels shows nowhere
            if expected.symbol() == " " && expected.bg == Color::Reset {
                assert_eq!(shown.bg, Color::Reset, "column {i}");
            } else {
                assert_eq!(shown, expected, "column {i}");
            }
        }
    }

    #[rstest]
    #[case("2024-01-01 01:02:03 +0000", false)]
    #[case("2024-01-01 01:02:04 +0000", true)]
    fn test_author_committer_date_comparison_uses_instant(
        #[case] committer_date: &str,
        #[case] expected: bool,
    ) {
        let commit = Commit {
            author_date: ZonedDateTime::strptime("%F %T %z", "2024-01-01 10:32:03 +0930").unwrap(),
            committer_date: ZonedDateTime::strptime("%F %T %z", committer_date).unwrap(),
            ..Commit::default()
        };

        assert_eq!(is_author_committer_different(&commit), expected);
    }
}
