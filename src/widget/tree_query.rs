use fuzzy_matcher::{skim::SkimMatcherV2, FuzzyMatcher};
use ratatui::{
    crossterm::event::{Event, KeyCode, KeyEvent},
    style::Style,
    text::{Line, Span},
};
use std::sync::LazyLock;
use tui_input::{backend::crossterm::EventHandler, Input};

use crate::{
    color::ColorTheme,
    context::AppContext,
    keybind::{Scope, UserEvent},
    keys::{KeyList, Keys},
    search::{case_insensitive, SearchKind, SearchOptions},
    widget::style::tabs_shown,
};

// What `/` does: searching, which goes to what matches, or filtering, which shows only that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    Search,
    Filter,
}

// The filter applied isn't kept here but by what it filters, like the tree, see
// `FileTreeState::filter`: the query has it only while it is typed, see `typed_filter`.
#[derive(Debug, Default, Clone)]
pub struct TreeQuery {
    // the query being typed, applied live
    editing: Option<Editing>,
    search: Option<String>,
}

#[derive(Debug, Clone)]
enum Editing {
    // from the row of what is searched, where it finds its first match while it is typed
    Search { input: Input, from: usize },
    Filter(Input),
}

impl Editing {
    fn kind(&self) -> QueryKind {
        match self {
            Editing::Search { .. } => QueryKind::Search,
            Editing::Filter(_) => QueryKind::Filter,
        }
    }

    fn input(&mut self) -> &mut Input {
        match self {
            Editing::Search { input, .. } | Editing::Filter(input) => input,
        }
    }
}

impl TreeQuery {
    // A search already applied, like after a reload.
    pub fn with_search(search: String) -> Self {
        TreeQuery {
            search: Some(search),
            ..Default::default()
        }
    }

    // The search applied, the one being typed kept as typed so far but no longer typed.
    pub fn applied(&self) -> Self {
        TreeQuery {
            search: self.search.clone(),
            ..Default::default()
        }
    }

    // Starts typing the search, from its current value, `from` being the row of what has the
    // focus, which it goes from while it is typed.
    pub fn start_search(&mut self, from: usize) {
        let input = Input::new(self.search.clone().unwrap_or_default());
        self.editing = Some(Editing::Search { input, from });
    }

    // Starts typing the filter, from the one applied now.
    pub fn start_filter(&mut self, applied: Option<&str>) {
        let input = Input::new(applied.unwrap_or_default().to_string());
        self.editing = Some(Editing::Filter(input));
    }

    // The row a search goes from: the one it started from while it is typed, else the selected
    // one, so the query finds its first match from where it began, and the next ones from the
    // selection.
    pub fn step_from(&self, selected: usize) -> usize {
        match self.editing {
            Some(Editing::Search { from, .. }) => from,
            _ => selected,
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    // What applying the query being typed again changes, once its options are.
    pub fn editing_change(&self) -> Option<QueryKind> {
        self.editing.as_ref().map(Editing::kind)
    }

    // Enter keeps the query, Esc clears it; other keys edit it, which applies it right away: a
    // filter changed is applied as `typed_filter` says.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<QueryKind> {
        let editing = self.editing.as_mut()?;
        let kind = editing.kind();
        let input = editing.input();
        match key.code {
            KeyCode::Enter => {
                self.editing = None;
                return None;
            }
            KeyCode::Esc => self.editing = None,
            _ => {
                input.handle_event(&Event::Key(key));
            }
        }
        if kind == QueryKind::Search {
            self.search = self.typed().map(String::from);
        }
        Some(kind)
    }

    // The query being typed, none once cleared with Esc or while empty.
    fn typed(&self) -> Option<&str> {
        let value = match self.editing.as_ref()? {
            Editing::Search { input, .. } | Editing::Filter(input) => input.value(),
        };
        Some(value).filter(|v| !v.is_empty())
    }

    // The filter to apply while it is typed, none once cleared with Esc.
    pub fn typed_filter(&self) -> Option<&str> {
        self.typed()
            .filter(|_| matches!(self.editing, Some(Editing::Filter(_))))
    }

    // Clears the search; returns whether there was one.
    pub fn clear(&mut self) -> bool {
        self.search.take().is_some()
    }

    pub fn search(&self) -> Option<&str> {
        self.search.as_deref()
    }

    // The query being typed, as shown in the status line: (text, cursor byte index).
    pub fn status_input(&self) -> Option<(String, usize)> {
        let mut editing = self.editing.clone()?;
        let prefix = prefix(editing.kind());
        let input = editing.input();
        let value = input.value();
        let cursor = value
            .char_indices()
            .nth(input.cursor())
            .map_or(value.len(), |(index, _)| index);
        Some((format!("{prefix}{value}"), prefix.len() + cursor))
    }

    // A short description of the search and of `filter`, the one applied, for titles.
    pub fn indicator(&self, filter: Option<&str>) -> Option<String> {
        let parts: Vec<String> = [
            self.search
                .as_ref()
                .map(|s| format!("{}{s}", prefix(QueryKind::Search))),
            filter.map(|f| format!("{}{f}", prefix(QueryKind::Filter))),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join("  "))
    }
}

fn prefix(kind: QueryKind) -> &'static str {
    match kind {
        QueryKind::Search => "/",
        QueryKind::Filter => "filter: ",
    }
}

static SMART_CASE_MATCHER: LazyLock<SkimMatcherV2> = LazyLock::new(SkimMatcherV2::default);
static CASE_SENSITIVE_MATCHER: LazyLock<SkimMatcherV2> =
    LazyLock::new(|| SkimMatcherV2::default().respect_case());

fn path_matcher(smart_case: bool) -> &'static SkimMatcherV2 {
    if smart_case {
        &SMART_CASE_MATCHER
    } else {
        &CASE_SENSITIVE_MATCHER
    }
}

// Whether a name, like a path or a field of a commit, matches `query`, see `match_ranges`.
// Asked of every field of every commit as a search is typed, it finds no ranges.
pub fn name_matches(name: &str, query: &str, options: SearchOptions) -> bool {
    // yes or no: a lowercased copy alone, not the map of where each character was that
    // `match_range` makes to say where; asked of every row of a tree as the filter is typed
    if !name.is_ascii() && case_insensitive(options.smart_case, query) {
        // each character on its own, as `match_range` lowers them: the whole string's makes a
        // final Σ ς, which the highlight would have as σ
        let lower: String = name.chars().flat_map(char::to_lowercase).collect();
        let query = query.to_lowercase();
        if !options.fuzzy || query.is_empty() {
            return lower.contains(&query);
        }
        return CASE_SENSITIVE_MATCHER.fuzzy_match(&lower, &query).is_some();
    }
    if !options.fuzzy || query.is_empty() {
        return match_range(name, query, options).is_some();
    }
    path_matcher(options.smart_case)
        .fuzzy_match(name, query)
        .is_some()
}

// The byte range of the first occurrence of `query` in `text`, smart case or case-sensitive; the
// search of text, like diffs and files, which isn't fuzzy.
pub fn match_range(
    text: &str,
    query: &str,
    options: SearchOptions,
) -> Option<std::ops::Range<usize>> {
    if !case_insensitive(options.smart_case, query) {
        let start = text.find(query)?;
        return Some(start..start + query.len());
    }
    // the usual case, without allocating: searched for every field of every commit as typed
    if text.is_ascii() && query.is_ascii() {
        let (text, query) = (text.as_bytes(), query.as_bytes());
        let start = text
            .windows(query.len().max(1))
            .position(|w| w.eq_ignore_ascii_case(query))
            .or_else(|| query.is_empty().then_some(0))?;
        return Some(start..start + query.len());
    }
    let (lower, origins) = lowercased(text);
    let query = query.to_lowercase();
    let start = lower.find(&query)?;
    let end = start + query.len();
    // whole characters of `text`: the one it starts in, up to the next one not part of it
    let first = origins.partition_point(|(from, _)| *from < start);
    let first = origins.get(first).map_or(text.len(), |(_, at)| *at);
    let last = origins[..origins.partition_point(|(from, _)| *from < end)].last();
    let last = last.map_or(first, |(_, at)| {
        text[*at..]
            .chars()
            .next()
            .map_or(*at, |c| at + c.len_utf8())
    });
    Some(first..last.max(first))
}

// `text` with each char lowercased, which can change byte lengths and make several of one; for
// each char of it, where it is in it and where the one it came from is in `text`.
fn lowercased(text: &str) -> (String, Vec<(usize, usize)>) {
    let mut lower = String::new();
    let mut origins = Vec::new();
    for (at, c) in text.char_indices() {
        for l in c.to_lowercase() {
            origins.push((lower.len(), at));
            lower.push(l);
        }
    }
    (lower, origins)
}

// Which way to go from the selection, to the next or the previous one; round, see `around`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toward {
    Next,
    Previous,
}

impl Toward {
    // `next` one way, the other event the other way.
    pub fn of(event: UserEvent, next: UserEvent) -> Self {
        if event == next {
            Toward::Next
        } else {
            Toward::Previous
        }
    }

    // `n` this way: as it is going next, negated going back.
    pub fn signed(self, n: isize) -> isize {
        match self {
            Toward::Next => n,
            Toward::Previous => -n,
        }
    }

    // The index of `len` after or before `index`, round; from none, the first or the last.
    pub fn around(self, index: Option<usize>, len: usize) -> usize {
        match (index, self) {
            (Some(i), Toward::Next) => (i + 1) % len,
            (Some(i), Toward::Previous) => (i + len - 1) % len,
            (None, Toward::Next) => 0,
            (None, Toward::Previous) => len - 1,
        }
    }
}

impl From<Toward> for SearchDirection {
    fn from(toward: Toward) -> Self {
        match toward {
            Toward::Next => SearchDirection::Next,
            Toward::Previous => SearchDirection::Previous,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDirection {
    // the selected row if it matches, else the next match
    Current,
    Next,
    Previous,
}

// The row of the `count` matching, in `direction` around from `start` (the row of the last match,
// or the selection); every row is tried once.
pub fn find_around(
    count: usize,
    start: usize,
    direction: SearchDirection,
    matches: impl Fn(usize) -> bool,
) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let start = start.min(count - 1);
    let row = |i: usize| match direction {
        SearchDirection::Current => (start + i) % count,
        SearchDirection::Next => (start + 1 + i) % count,
        SearchDirection::Previous => (start + count * 2 - 1 - i) % count,
    };
    (0..count).map(row).find(|&r| matches(r))
}

// Highlights the match of `query` in the last span of a line, its text after any line numbers.
pub fn highlight_match(
    line: &mut Line<'_>,
    query: &str,
    options: SearchOptions,
    theme: &ColorTheme,
) {
    let text: String = line
        .spans
        .iter()
        .skip(1)
        .map(|s| s.content.as_ref())
        .collect();
    if let Some(matched) = match_range(&text, query, options) {
        patch_range(line, matched, match_style(theme));
    }
}

// The style of what a search matches, the same everywhere.
pub fn match_style(theme: &ColorTheme) -> Style {
    Style::default()
        .fg(theme.list_match_fg)
        .bg(theme.list_match_bg)
}

// `shown`, the start of `text` (all of it, or a short hash), in `style`, with what `search` matches
// in `text`, see `match_ranges`, highlighted where it is shown.
pub fn highlighted_text(
    text: &str,
    shown: usize,
    style: Style,
    search: Option<&str>,
    options: SearchOptions,
    theme: &ColorTheme,
) -> Vec<Span<'static>> {
    let shown = &text[..shown];
    let ranges = search.map_or(vec![], |query| match_ranges(text, query, options));
    let mut spans = Vec::new();
    let mut at = 0;
    for range in ranges.into_iter().filter(|r| r.start < shown.len()) {
        let end = range.end.min(shown.len());
        spans.push(Span::styled(
            tabs_shown(&shown[at..range.start]).into_owned(),
            style,
        ));
        let matched = style.patch(match_style(theme));
        spans.push(Span::styled(
            tabs_shown(&shown[range.start..end]).into_owned(),
            matched,
        ));
        at = end;
    }
    spans.push(Span::styled(tabs_shown(&shown[at..]).into_owned(), style));
    spans
}

// Patches `style` onto the bytes `range` of the text after the first span, a line number.
pub fn patch_range(line: &mut Line<'_>, range: std::ops::Range<usize>, style: Style) {
    if line.spans.is_empty() {
        return;
    }
    let mut spans = Vec::new();
    let mut offset = 0;
    for span in line.spans.drain(1..) {
        let len = span.content.len();
        let start = range.start.clamp(offset, offset + len) - offset;
        let end = range.end.clamp(offset, offset + len) - offset;
        for (part, patched) in [(0..start, false), (start..end, true), (end..len, false)] {
            if part.is_empty() {
                continue;
            }
            let part = Span::styled(span.content[part].to_string(), span.style);
            spans.push(if patched {
                part.patch_style(style)
            } else {
                part
            });
        }
        offset += len;
    }
    line.spans.extend(spans);
}

// The byte ranges of `name` matching `query`, as every search of names matches: the commit list,
// the file trees and the commits of the blame and the timeline. The letters a fuzzy match picks,
// joined where they follow each other, or the substring; smart case or case-sensitive.
pub fn match_ranges(
    name: &str,
    query: &str,
    options: SearchOptions,
) -> Vec<std::ops::Range<usize>> {
    // nothing typed matches everything, as a substring does
    if !options.fuzzy || query.is_empty() {
        return match_range(name, query, options).into_iter().collect();
    }
    // where the chars picked are in `name`, in order as the matcher gives them; it ignores the
    // case of ASCII letters only
    let picked: Option<Vec<usize>> =
        if !name.is_ascii() && case_insensitive(options.smart_case, query) {
            let (lower, origins) = lowercased(name);
            let found = CASE_SENSITIVE_MATCHER.fuzzy_indices(&lower, &query.to_lowercase());
            found.map(|(_, indices)| indices.into_iter().map(|i| origins[i].1).collect())
        } else {
            let starts: Vec<usize> = name.char_indices().map(|(at, _)| at).collect();
            let found = path_matcher(options.smart_case).fuzzy_indices(name, query);
            found.map(|(_, indices)| indices.into_iter().map(|i| starts[i]).collect())
        };
    let picked = picked.unwrap_or_default();
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for (at, c) in name.char_indices() {
        if picked.binary_search(&at).is_err() {
            continue;
        }
        match ranges.last_mut() {
            Some(last) if last.end == at => last.end = at + c.len_utf8(),
            _ => ranges.push(at..at + c.len_utf8()),
        }
    }
    ranges
}

// The keys while typing a search or filter, of what the kind says is searched; those of the options
// say how they are set.
pub fn register_typing_keys(k: &mut Keys<(SearchKind, SearchOptions)>) {
    use UserEvent::*;
    k.add(
        &[SearchTargetToggle],
        "target",
        "Toggle what the search of the commit list looks in",
    )
    .when(|(kind, _)| kind.has_target())
    .short(|(_, options)| options.target.as_str().into());
    k.add(
        &[SmartCaseToggle],
        "smart case",
        "Toggle smart case or case-sensitive, for every search",
    )
    .short(|(_, options)| options.case_name().into());
    k.add(
        &[FuzzyToggle],
        "fuzzy",
        "Toggle fuzzy match, for every search but of text",
    )
    .when(|(kind, _)| kind.has_fuzzy())
    .short(|(_, options)| options.matcher_name().into());
    k.add(&[Confirm], "apply", "Keep the query");
    k.add(&[Cancel], "cancel", "Clear the query");
}

pub fn typing_keys(options: SearchOptions, kind: SearchKind) -> KeyList {
    let view = (kind, options);
    let mut keys = Keys::of(&view);
    register_typing_keys(&mut keys);
    keys.list()
}

// The options toggled while typing a search: smart case, and fuzzy matching and what the commit
// list's looks in where they apply (see `SearchKind`); returns whether `key` toggled one, the
// search to be applied again then.
pub fn toggle_search_option(ctx: &AppContext, key: &KeyEvent, kind: SearchKind) -> bool {
    let mut options = ctx.search_options.get();
    match ctx.keybind.event_in(Scope::Global, key) {
        Some(UserEvent::SmartCaseToggle) => options.smart_case = !options.smart_case,
        Some(UserEvent::FuzzyToggle) if kind.has_fuzzy() => options.fuzzy = !options.fuzzy,
        Some(UserEvent::SearchTargetToggle) if kind.has_target() => {
            options.target = options.target.next()
        }
        _ => return false,
    }
    ctx.search_options.set(options);
    true
}

// A key typed into a search or filter: toggling an option applies it again, other keys edit it.
// Returns what to apply: nothing for the keys of a paste but its last, so a long query pasted
// over a big list is searched once, see `App::paste`.
pub fn type_query(
    ctx: &AppContext,
    query: &mut TreeQuery,
    key: KeyEvent,
    kind: SearchKind,
) -> Option<QueryKind> {
    let change = if toggle_search_option(ctx, &key, kind) {
        query.editing_change()
    } else {
        query.handle_key(key)
    };
    change.filter(|_| !ctx.pasting.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The filter and the highlight lower a name alike: the filter kept "ΟΔΟΣ" for "οδος" with
    // nothing highlighted, and hid it for "οδοσ", which the highlight matched.
    #[test]
    fn test_filter_and_highlight_lower_a_final_sigma_alike() {
        let options = SearchOptions {
            fuzzy: false,
            smart_case: true,
            ..Default::default()
        };
        for query in ["οδος", "οδοσ"] {
            let filtered = name_matches("ΟΔΟΣ", query, options);
            let highlighted = match_range("ΟΔΟΣ", query, options).is_some();
            assert_eq!(filtered, highlighted, "{query}");
        }
    }

    // Whether a name matches is what its ranges say, which drawing highlights, in every mode.
    #[test]
    fn test_name_matches_as_its_ranges_say() {
        let names = [
            "src/main.rs",
            "Fix the Parser",
            "naïve café",
            "KÖLN İx",
            "",
            "aaa",
        ];
        let queries = [
            "", "main", "MAIN", "fp", "FP", "café", "Ï", "kö", "ix", "zz", "a",
        ];
        for fuzzy in [false, true] {
            for smart_case in [false, true] {
                let options = SearchOptions {
                    fuzzy,
                    smart_case,
                    ..Default::default()
                };
                for (name, query) in names
                    .iter()
                    .flat_map(|n| queries.iter().map(move |q| (n, q)))
                {
                    assert_eq!(
                        name_matches(name, query, options),
                        !match_ranges(name, query, options).is_empty(),
                        "{name:?} {query:?} {options:?}"
                    );
                }
            }
        }
    }

    fn type_str(query: &mut TreeQuery, text: &str) {
        for c in text.chars() {
            query.handle_key(KeyEvent::from(KeyCode::Char(c)));
        }
    }

    #[test]
    fn test_match_range_where_lowercase_changes_lengths() {
        let smart = SearchOptions {
            smart_case: true,
            ..Default::default()
        };
        // İ lowercases to two chars, three bytes
        assert_eq!(match_range("İx Foo", "foo", smart), Some(4..7));
        assert_eq!(match_range("İx Foo", "i̇x", smart), Some(0..3));
        assert_eq!(match_range("İx Foo", "Foo", smart), Some(4..7));
        assert_eq!(match_range("İx Foo", "FOO", smart), None);
    }

    #[test]
    fn test_tree_query() {
        let mut query = TreeQuery::default();
        assert_eq!(query.indicator(None), None);

        // typing applies the search live, enter keeps it
        query.start_search(0);
        type_str(&mut query, "ma");
        assert_eq!(query.search(), Some("ma"));
        assert_eq!(query.status_input(), Some(("/ma".into(), 3)));
        query.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(!query.is_editing());

        // a filter typed from the one applied, to apply; esc clears it, the search stays
        query.start_filter(Some("sr"));
        assert_eq!(query.typed_filter(), Some("sr"));
        type_str(&mut query, "c");
        assert_eq!(query.typed_filter(), Some("src"));
        assert_eq!(query.search(), Some("ma"));
        assert_eq!(
            query.indicator(query.typed_filter()),
            Some("/ma  filter: src".into())
        );
        query.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(query.typed_filter(), None);
        assert_eq!(query.search(), Some("ma"));

        // a search goes from where it started while it is typed, else from the selection
        query.start_search(4);
        assert_eq!(query.step_from(7), 4);
        query.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(query.step_from(7), 7);
        query.start_filter(None);
        assert_eq!(query.step_from(7), 7);
        query.handle_key(KeyEvent::from(KeyCode::Enter));

        // clearing removes the search
        assert!(query.clear());
        assert!(!query.clear());
    }

    #[test]
    fn test_name_matches() {
        let smart_case = SearchOptions {
            smart_case: true,
            ..Default::default()
        };
        assert!(name_matches("src/Main.rs", "main", smart_case));
        assert!(!name_matches("src/main.rs", "Main", smart_case));
        assert!(name_matches("src/Main.rs", "Main", smart_case));
        assert_eq!(match_range("src/Main.rs", "main", smart_case), Some(4..8));
        assert_eq!(match_range("README", "x", smart_case), None);
    }

    #[test]
    fn test_fuzzy_paths() {
        let name_matches_with = |path, query, fuzzy, smart_case| {
            let options = SearchOptions {
                fuzzy,
                smart_case,
                ..Default::default()
            };
            name_matches(path, query, options)
        };
        assert!(name_matches_with("src/widget/diff.rs", "swd", true, true));
        assert!(!name_matches_with("src/widget/diff.rs", "swd", false, true));
        assert!(!name_matches_with("src/main.rs", "Main", true, true));
        assert!(!name_matches_with("src/main.rs", "xyz", true, true));
        // case-sensitive: a lowercase query no longer matches an uppercase path
        assert!(name_matches_with("src/Main.rs", "main", false, true));
        assert!(!name_matches_with("src/Main.rs", "main", false, false));
        assert!(!name_matches_with("src/Main.rs", "mn", true, false));
        assert!(name_matches_with("src/Main.rs", "Mn", true, false));
        // the picked letters of the name, joined where they follow each other; by bytes
        let fuzzy = SearchOptions {
            fuzzy: true,
            ..Default::default()
        };
        assert_eq!(match_ranges("dïff.rs", "dïrs", fuzzy), [0..3, 6..8]);
        // only the rest of the path matched
        assert!(match_ranges("diff.rs", "src", fuzzy).is_empty());
    }

    // The matches are of whole characters of the text as it is, though lowercasing one can make
    // more of them, as İ does i and a combining dot.
    #[test]
    fn test_matches_are_of_the_original_characters() {
        for (text, query, smart_case, fuzzy, expected) in [
            ("Serkan Tüysüz", "Tysz", false, true, "Tysz"),
            ("更新📚", "更📚", false, true, "更📚"),
            ("café", "é", false, false, "é"),
            ("İstanbul", "is", true, true, "İs"),
            ("İstanbul", "i\u{307}", true, true, "İ"),
            ("KÖLN", "kö", true, true, "KÖ"),
            ("ПРИВЕТ", "прт", true, true, "ПРТ"),
            // a capital typed is matched as it is
            ("Köln KÖLN", "KÖ", true, true, "KÖ"),
            ("İstanbul", "i", true, false, "İ"),
            ("İstanbul", "stan", true, false, "stan"),
            ("Köln", "kö", true, true, "Kö"),
            ("Köln", "kö", true, false, "Kö"),
        ] {
            let options = SearchOptions {
                smart_case,
                fuzzy,
                ..Default::default()
            };
            let ranges = match_ranges(text, query, options);
            let matched: String = ranges.into_iter().map(|range| &text[range]).collect();
            assert_eq!(matched, expected, "{text:?} / {query:?}");
        }
    }
}
