use std::cell::Cell;

use ratatui::{
    buffer::Buffer, crossterm::event::KeyEvent, layout::Rect, style::Style, widgets::Widget,
};
use ratatui_textarea::{CursorMove, DataCursor, WrapMode};

use crate::{keybind::UserEvent, widget::style::ScrollState};

// Whether the text shows the caret, while it is typed into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caret {
    Shown,
    Hidden,
}

// How long lines show: wrapped, or scrolled sideways like a one-line input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lines {
    Wrapped,
    Scrolled,
}

// The commit message editor: ratatui-textarea, with its Emacs-like keys, undo (ctrl-u), redo
// (ctrl-r) and moving by word; long lines wrap at words.
#[derive(Debug, Clone)]
pub struct TextArea {
    inner: ratatui_textarea::TextArea<'static>,
    // rows scrolled from the top while the text is shown without the caret
    scroll: ScrollState,
    // how it was last drawn, None before, to scroll by its rows and to find the text clicked
    drawn: Cell<Option<Drawn>>,
    // the character last clicked, (row, column), which dragging selects from
    clicked: Option<(usize, usize)>,
}

// See `TextArea::render`.
#[derive(Debug, Clone, Copy)]
struct Drawn {
    area: Rect,
    caret: Caret,
    lines: Lines,
}

impl Default for TextArea {
    fn default() -> Self {
        Self::new("")
    }
}

impl TextArea {
    // The cursor is placed at the end of the text.
    pub fn new(text: &str) -> Self {
        let mut inner =
            ratatui_textarea::TextArea::new(text.split('\n').map(String::from).collect());
        inner.set_wrap_mode(WrapMode::WordOrGlyph);
        inner.set_cursor_line_style(Style::default());
        inner.move_cursor(CursorMove::Bottom);
        inner.move_cursor(CursorMove::End);
        Self {
            inner,
            scroll: ScrollState::default(),
            drawn: Cell::new(None),
            clicked: None,
        }
    }

    pub fn text(&self) -> String {
        self.inner.lines().join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    // (row, column in chars)
    #[cfg(test)]
    pub fn cursor(&self) -> (usize, usize) {
        let cursor = self.inner.cursor();
        (cursor.0, cursor.1)
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        // typing shows the caret, which the viewport follows again
        self.scroll.offset = 0;
        self.clicked = None;
        self.inner.input(key);
    }

    // Scrolls the text by the scroll keys, like the other text (see `ScrollState`), shown without
    // the caret; returns whether `event` was one of them.
    pub fn scroll(&mut self, event: UserEvent) -> bool {
        let drawn = self.drawn.get();
        let height = drawn.map_or(0, |drawn| drawn.area.height as usize);
        self.scroll.height = height;
        if !self.scroll.handle_scroll(event) {
            return false;
        }
        // no further than the last row, from the rows it takes once wrapped
        let rows = match drawn {
            Some(Drawn {
                area,
                lines: Lines::Wrapped,
                ..
            }) => self.wrapped_rows(area.width),
            _ => self.inner.lines().len(),
        };
        self.scroll.fit(rows.max(1), height.max(1), 0);
        true
    }

    // The screen rows the lines take, wrapped at `width`, like the textarea wraps them at words.
    fn wrapped_rows(&self, width: u16) -> usize {
        let width = (width as usize).max(1);
        self.inner
            .lines()
            .iter()
            .map(|line| textwrap::wrap(line, width).len().max(1))
            .sum()
    }

    // Draws the text in `style`, that selected in `selected`: while typing with the caret, scrolled
    // to it, else from the last rows scrolled to by the scroll keys.
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        style: Style,
        selected: Style,
        caret: Caret,
        lines: Lines,
    ) {
        let drawn = Drawn { area, caret, lines };
        self.drawn.set(Some(drawn));
        self.draw(drawn, buf, style, selected);
    }

    // Moves the caret to the text drawn at the cell (`x`, `y`), or the nearest on its row, what
    // is shown staying where it is; on no row of the text, the caret stays.
    pub fn click(&mut self, x: u16, y: u16) {
        self.deselect();
        let Some(drawn) = self.drawn.get() else {
            return;
        };
        if self.is_empty() || !(drawn.area.top()..drawn.area.bottom()).contains(&y) {
            return;
        }
        let at = self.go_on_from(drawn, x, y);
        self.jump(at);
        self.clicked = Some(at);
        self.scroll.offset = 0;
        // a click types there: drawn again, the caret shows
        let caret = Caret::Shown;
        self.drawn.set(Some(Drawn { caret, ..drawn }));
    }

    // Selects from the character clicked to the one drawn at the cell (`x`, `y`), both included.
    // Past the text shown, it scrolls there by a row, or a column.
    pub fn drag_to(&mut self, x: u16, y: u16) {
        let (Some(from), Some(drawn)) = (self.clicked, self.drawn.get()) else {
            return;
        };
        let to = self.go_on_from(drawn, x, y);
        let after = |(row, column): (usize, usize)| (row, column + 1);
        let (start, end) = match from <= to {
            true => (from, after(to)),
            false => (after(from), to),
        };
        self.inner.cancel_selection();
        self.jump(start);
        self.inner.start_selection();
        self.jump(end);
    }

    // The text selected, None when there is none.
    pub fn selected(&self) -> Option<String> {
        let ((first, start), (last, end)) = self.inner.selection_range()?;
        let lines = &self.inner.lines()[first..=last];
        let part = |(i, line): (usize, &String)| -> String {
            let end = if first + i == last { end } else { usize::MAX };
            let start = if i == 0 { start } else { 0 };
            line.chars().take(end).skip(start).collect()
        };
        let text = lines.iter().enumerate().map(part).collect::<Vec<_>>();
        Some(text.join("\n")).filter(|text| !text.is_empty())
    }

    pub fn deselect(&mut self) {
        self.inner.cancel_selection();
        self.clicked = None;
    }

    // Moves the caret, clamped to the text.
    fn jump(&mut self, (row, column): (usize, usize)) {
        let cell = |at: usize| u16::try_from(at).unwrap_or(u16::MAX);
        self.inner
            .move_cursor(CursorMove::Jump(cell(row), cell(column)));
    }

    // Goes on from the text scrolled as `drawn`, so it is drawn so again; returns the character
    // there at the cell (`x`, `y`), a cell past the area at the most.
    fn go_on_from(&mut self, drawn: Drawn, x: u16, y: u16) -> (usize, usize) {
        let area = drawn.area;
        let style = Style::default();
        let mut inner = self.draw(drawn, &mut Buffer::empty(area), style, style);
        let (top, left) = inner.scroll_offset();
        // the text's row or column at `at`, the first one shown being `first`
        let shown = |at: u16, start: u16, size: u16, first: u16| {
            let at = i32::from(at) - i32::from(start);
            (i32::from(first) + at.clamp(-1, size.into())).max(0) as usize
        };
        let row = shown(y, area.y, area.height, top);
        let column = shown(x, area.x, area.width, left);
        let DataCursor(row, column) = inner.screen_to_data(row, column);
        inner.set_cursor_style(self.inner.cursor_style());
        inner.set_wrap_mode(self.inner.wrap_mode());
        self.inner = inner;
        (row, column)
    }

    // Draws a copy as `drawn` says, see `render`; returns it, scrolled as drawn.
    fn draw(
        &self,
        Drawn { area, caret, lines }: Drawn,
        buf: &mut Buffer,
        style: Style,
        selected: Style,
    ) -> ratatui_textarea::TextArea<'static> {
        // a copy to style and scroll, the text is short
        let mut inner = self.inner.clone();
        inner.set_style(style);
        inner.set_selection_style(selected);
        if lines == Lines::Scrolled {
            inner.set_wrap_mode(WrapMode::None);
        }
        if caret == Caret::Hidden {
            inner.cancel_selection();
            inner.set_cursor_style(style);
            inner.move_cursor(CursorMove::Top);
            inner.move_cursor(CursorMove::Head);
            if self.scroll.offset != 0 {
                // the textarea works out how its lines wrap while drawing; a first draw fills that
                // in, so scrolling counts the wrapped rows instead of the logical lines
                let mut settle = Buffer::empty(area);
                inner.render(area, &mut settle);
                let rows = i16::try_from(self.scroll.offset).unwrap_or(i16::MAX);
                inner.scroll((rows, 0));
            }
        }
        inner.render(area, buf);
        inner
    }
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    use super::*;

    fn type_keys(text_area: &mut TextArea, codes: &[KeyCode]) {
        for code in codes {
            text_area.handle_key(KeyEvent::from(*code));
        }
    }

    #[test]
    fn test_editing() {
        let mut text_area = TextArea::default();
        assert!(text_area.is_empty());

        type_keys(
            &mut text_area,
            &[
                KeyCode::Char('f'),
                KeyCode::Char('ö'),
                KeyCode::Char('x'),
                KeyCode::Enter,
                KeyCode::Char('b'),
            ],
        );
        assert_eq!(text_area.text(), "föx\nb");
        assert_eq!(text_area.cursor(), (1, 1));

        // up keeps the column, then edit in the middle of a multi-byte line
        type_keys(
            &mut text_area,
            &[KeyCode::Up, KeyCode::Right, KeyCode::Backspace],
        );
        assert_eq!(text_area.text(), "fx\nb");

        // backspace at the start of a line joins it with the previous one
        type_keys(
            &mut text_area,
            &[KeyCode::Down, KeyCode::Home, KeyCode::Backspace],
        );
        assert_eq!(text_area.text(), "fxb");
        assert_eq!(text_area.cursor(), (0, 2));

        // ctrl-u undoes
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        text_area.handle_key(ctrl('u'));
        assert_eq!(text_area.text(), "fx\nb");

        assert_eq!(TextArea::new("a\nbc").cursor(), (1, 2));
    }

    #[test]
    fn test_scrolls_the_shown_rows() {
        let mut text = TextArea::new("a\nb\nc\nd\ne");
        let area = Rect::new(0, 0, 10, 3);
        let style = Style::default();
        let first = |text: &TextArea| {
            let mut buf = Buffer::empty(area);
            text.render(area, &mut buf, style, style, Caret::Hidden, Lines::Wrapped);
            let row: String = (0..area.width).map(|x| buf[(x, 0)].symbol()).collect();
            row.trim().to_string()
        };
        assert_eq!(first(&text), "a");
        // a line, then a page (clamped to the last rows: c, d, e)
        assert!(text.scroll(UserEvent::ScrollDown));
        assert_eq!(first(&text), "b");
        assert!(text.scroll(UserEvent::PageDown));
        assert_eq!(first(&text), "c");
        // typing shows the caret again, from the top
        text.handle_key(KeyEvent::from(KeyCode::Char('x')));
        assert_eq!(first(&text), "a");
    }

    #[test]
    fn test_scrolls_a_wrapped_long_line() {
        let mut text = TextArea::new(&(0..20).map(|i| format!("word{i} ")).collect::<String>());
        let area = Rect::new(0, 0, 10, 3);
        let style = Style::default();
        let shown = |text: &TextArea| {
            let mut buf = Buffer::empty(area);
            text.render(area, &mut buf, style, style, Caret::Hidden, Lines::Wrapped);
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let before = shown(&text);
        assert!(text.scroll(UserEvent::PageDown));
        assert!(text.scroll.offset > 0, "the scroll moved");
        assert_ne!(shown(&text), before, "a wrapped long line scrolled");
    }

    // A click puts the caret on the text drawn there, what is shown staying as it was: wrapped,
    // scrolled to the caret or by the scroll keys, sideways, and with wide characters.
    #[test]
    fn test_click_moves_the_caret_where_drawn() {
        let numbered: String = (0..20).map(|i| format!("line{i}\n")).collect();
        let words = "one two three four five six";
        let (wrapped, scrolled) = (Lines::Wrapped, Lines::Scrolled);
        let page = [UserEvent::PageDown];
        for (text, lines, caret, scroll, at, expected) in [
            ("ab\ncd", wrapped, Caret::Hidden, &[][..], (1, 1), (1, 1)),
            // past the end of a line, and of the text
            ("ab\ncd", wrapped, Caret::Shown, &[], (7, 0), (0, 2)),
            ("ab\ncd", wrapped, Caret::Shown, &[], (1, 2), (1, 1)),
            // "one two" / "three four" / "five six"
            (words, wrapped, Caret::Hidden, &[], (2, 1), (0, 10)),
            // the last rows: line18, line19 and the empty one after
            (&numbered, wrapped, Caret::Shown, &[], (4, 0), (18, 4)),
            (&numbered, wrapped, Caret::Hidden, &page, (4, 1), (4, 4)),
            // the end shown, with the caret after it: "e six"
            (words, scrolled, Caret::Shown, &[], (0, 0), (0, 18)),
            (words, scrolled, Caret::Hidden, &[], (4, 0), (0, 4)),
            // two cells each
            ("日本語", scrolled, Caret::Hidden, &[], (4, 0), (0, 2)),
        ] {
            let mut text = TextArea::new(text);
            // off the corner, as in the panel
            let area = Rect::new(3, 5, 10, 3);
            let shown = |text: &TextArea, caret| {
                let mut buf = Buffer::empty(area);
                text.render(
                    area,
                    &mut buf,
                    Style::default(),
                    Style::default(),
                    caret,
                    lines,
                );
                let cells = buf.content.iter().map(|c| c.symbol());
                cells.collect::<String>()
            };
            shown(&text, caret);
            for event in scroll {
                assert!(text.scroll(*event));
            }
            let before = shown(&text, caret);
            text.click(area.x + at.0, area.y + at.1);
            assert_eq!(text.cursor(), expected, "{before:?}");
            assert_eq!(shown(&text, Caret::Shown), before);
        }
    }

    // On no row of the text, or on none drawn, the caret stays; what was typed stays too.
    #[test]
    fn test_click_off_the_text_keeps_the_caret() {
        let area = Rect::new(3, 5, 10, 3);
        let mut text = TextArea::new("abc");
        text.click(4, 5);
        assert_eq!(text.cursor(), (0, 3));
        let style = Style::default();
        let mut buf = Buffer::empty(area);
        text.render(area, &mut buf, style, style, Caret::Shown, Lines::Wrapped);
        for y in [0, 4, 8, u16::MAX] {
            text.click(4, y);
            assert_eq!(text.cursor(), (0, 3), "{y}");
        }
        // typed since drawn
        text.handle_key(KeyEvent::from(KeyCode::Char('d')));
        text.click(4, 5);
        assert_eq!(text.text(), "abcd");
        assert_eq!(text.cursor(), (0, 1));
        // left of the text, at the start of its line
        text.click(0, 5);
        assert_eq!(text.cursor(), (0, 0));
        // of no size, or with no text
        let none = Rect::new(3, 5, 0, 0);
        text.render(none, &mut buf, style, style, Caret::Hidden, Lines::Scrolled);
        text.click(3, 5);
        TextArea::default().click(3, 5);
    }

    // A drag selects from the character pressed to the one released on, both included, either way,
    // over lines and wrapped rows, scrolling past what is shown.
    #[test]
    fn test_drag_selects_the_text() {
        let area = Rect::new(3, 5, 10, 3);
        let numbered: String = (0..20).map(|i| format!("line{i}\n")).collect();
        let words = "one two three four five six";
        let (wrapped, scrolled) = (Lines::Wrapped, Lines::Scrolled);
        for (text, lines, from, to, expected) in [
            ("abcdef", scrolled, (1, 0), &[(3, 0)][..], "bcd"),
            ("abcdef", scrolled, (3, 0), &[(1, 0)], "bcd"),
            // back over where it started
            ("abcdef", scrolled, (3, 0), &[(5, 0), (2, 0)], "cd"),
            ("ab\n\ncd", wrapped, (1, 0), &[(0, 2)], "b\n\nc"),
            // "one two" / "three four" / "five six"
            (words, wrapped, (4, 0), &[(4, 1)], "two three"),
            ("日本語", scrolled, (2, 0), &[(5, 0)], "本語"),
            // a row past the bottom each time, then past the left
            (
                &numbered,
                wrapped,
                (4, 1),
                &[(4, 9), (4, 9)],
                "1\nline2\nline3\nline4",
            ),
            ("ab\ncd", wrapped, (1, 1), &[(-3, 0)], "ab\ncd"),
        ] {
            let mut text = TextArea::new(text);
            // shown from the top, as before typing in it
            let hidden = Caret::Hidden;
            let mut buf = Buffer::empty(area);
            let style = Style::default();
            text.render(area, &mut buf, style, style, hidden, lines);
            let cell = |(x, y): (i16, i16)| {
                (
                    area.x.checked_add_signed(x).unwrap(),
                    area.y.checked_add_signed(y).unwrap(),
                )
            };
            let (x, y) = cell(from);
            text.click(x, y);
            assert_eq!(text.selected(), None);
            for to in to {
                let (x, y) = cell(*to);
                text.drag_to(x, y);
            }
            assert_eq!(text.selected().as_deref(), Some(expected));

            // typed over, or deleted, and back with undo
            let whole = text.text();
            let mut typed = text.clone();
            typed.handle_key(KeyEvent::from(KeyCode::Char('X')));
            assert_eq!(typed.text(), whole.replacen(expected, "X", 1));
            for key in [KeyCode::Backspace, KeyCode::Delete] {
                let mut deleted = text.clone();
                deleted.handle_key(KeyEvent::from(key));
                assert_eq!(deleted.text(), whole.replacen(expected, "", 1));
                assert_eq!(deleted.selected(), None);
                deleted.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
                assert_eq!(deleted.text(), whole);
            }
        }
    }

    // The text selected shows so while typing, and no longer once the caret is hidden.
    #[test]
    fn test_selected_text_is_highlighted() {
        let area = Rect::new(0, 0, 6, 1);
        let mut text = TextArea::new("abcdef");
        let style = Style::default();
        let selected = Style::default().bg(ratatui::style::Color::Red);
        let shown = |text: &TextArea, caret| {
            let mut buf = Buffer::empty(area);
            text.render(area, &mut buf, style, selected, caret, Lines::Scrolled);
            let red = |x: &u16| buf[(*x, 0)].style().bg == selected.bg;
            (0..area.width).filter(red).collect::<Vec<_>>()
        };
        assert!(shown(&text, Caret::Hidden).is_empty());
        text.click(3, 0);
        text.drag_to(1, 0);
        // the caret on the first, drawn over it
        assert_eq!(shown(&text, Caret::Shown), [2, 3]);
        assert!(shown(&text, Caret::Hidden).is_empty());
    }
}
