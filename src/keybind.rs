use std::sync::LazyLock;

use crokey::{KeyCombinationFormat, OneToThree};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{de::Deserializer, Deserialize};

const DEFAULT_KEY_BIND: &str = include_str!("../assets/default-keybind.toml");

// Where keys are bound: the parts of the app that can have the focus, nested. A key is looked up
// from the focused scope outward, the first scope binding it wins, so a scope overrides the keys of
// those around it. Whether its event works where the focus is, the focused part registers, see
// `Keys`: the diff beside the files takes none of the files' keys, say.
//
// global
// ├─ graph                  the commands of the commit graph, bound here
// │  ├─ sidebar             the refs; the commands of the graph work on the selected ref
// │  ├─ commit_list
// │  ├─ file_history        the blame and the timeline of a file, over everything
// │  │  └─ file_history_pane the lines of the blame, the diff of the timeline
// │  └─ details
// │     └─ details_pane     the diff or preview beside the files
// ├─ local_changes
// │  └─ local_changes_diff
// └─ dialog                 the popups of the git commands
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    Global,
    Graph,
    Sidebar,
    CommitList,
    Details,
    DetailsPane,
    LocalChanges,
    LocalChangesDiff,
    FileHistory,
    FileHistoryPane,
    Dialog,
}

impl Scope {
    const ALL: [Scope; 11] = [
        Scope::Global,
        Scope::Graph,
        Scope::Sidebar,
        Scope::CommitList,
        Scope::Details,
        Scope::DetailsPane,
        Scope::LocalChanges,
        Scope::LocalChangesDiff,
        Scope::FileHistory,
        Scope::FileHistoryPane,
        Scope::Dialog,
    ];

    pub fn parent(self) -> Option<Scope> {
        match self {
            Scope::Global => None,
            Scope::Graph | Scope::LocalChanges | Scope::Dialog => Some(Scope::Global),
            Scope::Sidebar | Scope::CommitList | Scope::FileHistory | Scope::Details => {
                Some(Scope::Graph)
            }
            Scope::DetailsPane => Some(Scope::Details),
            Scope::LocalChangesDiff => Some(Scope::LocalChanges),
            Scope::FileHistoryPane => Some(Scope::FileHistory),
        }
    }

    // The scope and those around it, the innermost first.
    pub fn chain(self) -> impl Iterator<Item = Scope> {
        std::iter::successors(Some(self), |scope| scope.parent())
    }

    // Whether `self` is `scope` or inside it.
    fn within(self, scope: Scope) -> bool {
        self.chain().any(|s| s == scope)
    }

    pub fn name(self) -> &'static str {
        match self {
            Scope::Global => "global",
            Scope::Graph => "graph",
            Scope::Sidebar => "sidebar",
            Scope::CommitList => "commit_list",
            Scope::Details => "details",
            Scope::DetailsPane => "details_pane",
            Scope::LocalChanges => "local_changes",
            Scope::LocalChangesDiff => "local_changes_diff",
            Scope::FileHistory => "file_history",
            Scope::FileHistoryPane => "file_history_pane",
            Scope::Dialog => "dialog",
        }
    }
}

// The keys of each scope: single keys, and sequences of keys pressed one after another (written
// separated by spaces, like "] m").
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KeyBind {
    bindings: FxHashMap<(Scope, Vec<KeyEvent>), UserEvent>,
    // the events given keys, in the scope they were given in, `[]` included: a config's replace
    // the default keys of the event there, see `merge`
    set: FxHashSet<(Scope, UserEvent)>,
}

// How the keys pressed so far match the bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceMatch {
    // nothing is bound to them
    None,
    // they start a sequence, waiting for the next key
    Partial,
    Complete(UserEvent),
}

impl KeyBind {
    pub fn new(custom_keybind_patch: Option<KeyBind>) -> Self {
        let mut keybind: KeyBind =
            toml::from_str(DEFAULT_KEY_BIND).expect("default key bind should be correct");

        if let Some(custom_keybind_patch) = custom_keybind_patch {
            keybind.merge(custom_keybind_patch);
        }

        keybind
    }

    // Overrides with the keys and sequences of `patch`: an event it sets the keys of loses its
    // keys in that scope and the scopes inside it, none disabling it; a key bound in a scope
    // replaces what that key did in it and in the scopes inside it, sequences starting with it
    // included; a sequence replaces the key it starts with in its scope.
    fn merge(&mut self, patch: KeyBind) {
        for (scope, event) in &patch.set {
            (self.bindings).retain(|(s, _), bound| !(bound == event && s.within(*scope)));
        }
        for (scope, keys) in patch.bindings.keys() {
            match keys.as_slice() {
                [key] => self
                    .bindings
                    .retain(|(s, bound), _| !(s.within(*scope) && bound[0] == *key)),
                sequence => {
                    self.bindings.remove(&(*scope, vec![sequence[0]]));
                }
            }
        }
        self.bindings.extend(patch.bindings);
    }

    // What the keys pressed so far do in `scope`: from it outward, the first scope binding them, or
    // a sequence starting with them. Whether the event works there is the focused part's to say,
    // see `Keys`.
    pub fn resolve(&self, scope: Scope, pressed: &[KeyEvent]) -> SequenceMatch {
        for s in scope.chain() {
            if let Some(event) = self.bindings.get(&(s, pressed.to_vec())) {
                return SequenceMatch::Complete(*event);
            }
            if self.bindings.keys().any(|(bound_scope, keys)| {
                *bound_scope == s && keys.len() > pressed.len() && keys.starts_with(pressed)
            }) {
                return SequenceMatch::Partial;
            }
        }
        SequenceMatch::None
    }

    // The sequences the keys pressed so far start in `scope`, as `resolve` would finish them: the
    // keys left to press and the event, in the order of those keys.
    pub fn continuations(&self, scope: Scope, pressed: &[KeyEvent]) -> Vec<(String, UserEvent)> {
        let mut next: Vec<(String, UserEvent)> = self
            .bindings
            .iter()
            .filter(|((bound_scope, keys), event)| {
                keys.len() > pressed.len()
                    && keys.starts_with(pressed)
                    && self.does(scope, *bound_scope, keys, **event)
            })
            .map(|((_, keys), event)| (keys_to_string(&keys[pressed.len()..]), *event))
            .collect();
        next.sort_by(|a, b| a.0.cmp(&b.0));
        next
    }

    // Whether the keys, bound in `bound_scope`, do the event in `scope`: bound around it, and
    // typed there, each key but the last waiting for the next, and not doing something else.
    fn does(&self, scope: Scope, bound_scope: Scope, keys: &[KeyEvent], event: UserEvent) -> bool {
        scope.within(bound_scope)
            && (1..keys.len()).all(|n| self.resolve(scope, &keys[..n]) == SequenceMatch::Partial)
            && self.resolve(scope, keys) == SequenceMatch::Complete(event)
    }

    // The event of a single key in `scope`, see `resolve`.
    pub fn event_in(&self, scope: Scope, key: &KeyEvent) -> Option<UserEvent> {
        match self.resolve(scope, std::slice::from_ref(key)) {
            SequenceMatch::Complete(event) => Some(event),
            _ => None,
        }
    }

    // The keys bound to the event, in any scope: single keys first.
    #[cfg(test)]
    pub fn bound_events(&self) -> impl Iterator<Item = UserEvent> + '_ {
        self.bindings.values().copied()
    }

    // The keys doing the event in `scope`: bound in it or around it, and not doing something else
    // there, like y copying the lines of a diff where elsewhere it starts y y.
    fn sequences(&self, scope: Scope, user_event: UserEvent) -> Vec<&Vec<KeyEvent>> {
        let mut keys: Vec<&Vec<KeyEvent>> = self
            .bindings
            .iter()
            .filter(|((bound_scope, keys), event)| {
                **event == user_event && self.does(scope, *bound_scope, keys, user_event)
            })
            .map(|((_, keys), _)| keys)
            .collect();
        // KeyEvent orders partially, but key bindings compare
        keys.sort_by(|a, b| a.len().cmp(&b.len()).then(a.partial_cmp(b).unwrap()));
        keys.dedup();
        keys
    }

    #[cfg(test)]
    fn keys_for_event(&self, scope: Scope, user_event: UserEvent) -> Vec<String> {
        let keys = self.sequences(scope, user_event).into_iter();
        keys.map(|keys| keys_to_string(keys)).collect()
    }

    // The keys of the events for a hint, like "j/k" or "space/e": the shortest of each, with names
    // like Enter in lower case (but letters as they are, "A" is shift-a); empty when none is bound.
    pub fn short_keys(&self, scope: Scope, events: &[UserEvent]) -> String {
        let keys: Vec<String> = events
            .iter()
            .filter_map(|event| {
                let keys = self.sequences(scope, *event).into_iter();
                let keys = keys.map(|keys| keys.iter().map(|key| key_name(*key)).collect());
                keys.min_by_key(|key: &String| key.chars().count())
            })
            .collect();
        keys.join("/")
    }

    // Binds the keys of `key_events` (sequences when separated by spaces) to the event in `scope`.
    fn bind(
        &mut self,
        scope: Scope,
        user_event: UserEvent,
        key_events: &[String],
    ) -> Result<(), String> {
        for key_event_str in key_events {
            let parsed: Result<Vec<KeyEvent>, String> = key_event_str
                .split_whitespace()
                .map(parse_key_event)
                .collect();
            let keys = match parsed {
                Ok(keys) if !keys.is_empty() => keys,
                Ok(_) => return Err(format!("{key_event_str:?} is not a valid key event: empty")),
                Err(s) => return Err(format!("{key_event_str:?} is not a valid key event: {s:}")),
            };
            if let Some(conflict_user_event) = self.bindings.insert((scope, keys), user_event) {
                return Err(format!(
                    "{key_event_str:?} map to multiple events in {}: {user_event:?}, {conflict_user_event:?}",
                    scope.name()
                ));
            }
        }
        Ok(())
    }
}

// The keybind table: `event = [keys]`, bound in the event's own scope (see
// `UserEvent::home_scope`), and tables of scopes, `[keybind.details_pane]`, binding in them.
#[derive(Deserialize)]
#[serde(untagged)]
enum KeyBindEntry {
    Keys(Vec<String>),
    Scope(FxHashMap<String, Vec<String>>),
}

fn parse_user_event(name: &str) -> Result<UserEvent, String> {
    use serde::de::{value::StrDeserializer, IntoDeserializer};
    if let Some(n) = name.strip_prefix("focus_panel_") {
        let panel: usize = n
            .parse()
            .map_err(|_| format!("Invalid focus_panel_n format: {name}"))?;
        if panel == 0 {
            return Err("focus_panel_0 is not a panel; panels start at 1".into());
        }
        return Ok(UserEvent::FocusPanel(panel));
    }
    let deserializer: StrDeserializer<serde::de::value::Error> = name.into_deserializer();
    // serde's error lists every event, too long to read
    UserEvent::deserialize(deserializer).map_err(|_| format!("Unknown user event: {name}"))
}

impl<'de> Deserialize<'de> for KeyBind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let parsed_map = FxHashMap::<String, KeyBindEntry>::deserialize(deserializer)?;
        let mut keybind = KeyBind::default();
        let error = serde::de::Error::custom;
        for (name, entry) in parsed_map {
            let bindings = match entry {
                KeyBindEntry::Keys(keys) => {
                    let user_event = parse_user_event(&name).map_err(error)?;
                    vec![(user_event.home_scope(), user_event, keys)]
                }
                KeyBindEntry::Scope(table) => {
                    let scope = Scope::ALL
                        .into_iter()
                        .find(|scope| scope.name() == name)
                        .ok_or_else(|| error(format!("Unknown keybind scope: {name}")))?;
                    table
                        .into_iter()
                        .map(|(event_name, keys)| {
                            parse_user_event(&event_name).map(|event| (scope, event, keys))
                        })
                        .collect::<Result<Vec<_>, String>>()
                        .map_err(error)?
                }
            };
            for (scope, user_event, keys) in bindings {
                keybind.set.insert((scope, user_event));
                keybind.bind(scope, user_event, &keys).map_err(error)?;
            }
        }

        // a key starting a sequence cannot do something on its own in the same scope, the sequence
        // could not be typed; a scope inside it can bind the key, the sequence is typed elsewhere
        let sequences = keybind
            .bindings
            .iter()
            .filter(|((_, keys), _)| keys.len() > 1);
        for ((scope, keys), user_event) in sequences {
            if let Some(key_user_event) = keybind.bindings.get(&(*scope, vec![keys[0]])) {
                let msg = format!(
                    "{} starts the key sequence of {user_event:?}, so it cannot map to {key_user_event:?}",
                    key_event_to_string(keys[0])
                );
                return Err(error(msg));
            }
        }

        Ok(keybind)
    }
}

// A key like "ctrl-x" or "H" (shift-h), see `crokey::parse`. Keys pressed together are not
// supported, only one after another, see `parse_sequence`.
pub fn parse_key_event(raw: &str) -> Result<KeyEvent, String> {
    let key = crokey::parse(&raw.replace(' ', ""))
        .map_err(|e| e.to_string())?
        .normalized();
    match key.codes {
        OneToThree::One(code) => Ok(KeyEvent::new(code, key.modifiers)),
        _ => Err(format!(
            "{raw:?} presses several keys at once, which isn't supported"
        )),
    }
}

// A sequence is displayed with its keys one after another, like "]m".
pub fn keys_to_string(keys: &[KeyEvent]) -> String {
    keys.iter().map(|key| key_event_to_string(*key)).collect()
}

fn key_event_to_string(key_event: KeyEvent) -> String {
    match (key_event.code, key_event.modifiers) {
        // a capital letter alone is shift and the letter, like "H"
        (KeyCode::Char(c), KeyModifiers::SHIFT) => c.to_ascii_uppercase().into(),
        // which crokey names "Hyphen"
        (KeyCode::Char('-'), KeyModifiers::NONE) => "-".into(),
        _ => KEY_FORMAT.to_string(key_event),
    }
}

// A key as hints show it: names like Enter in lower case, letters as they are ("A" is shift-a).
fn key_name(key: KeyEvent) -> String {
    let name = key_event_to_string(key);
    match name.chars().count() {
        1 => name,
        _ => name.to_lowercase(),
    }
}

// "Ctrl-Alt-Shift-x", "Enter", "PageUp", "F12"
static KEY_FORMAT: LazyLock<KeyCombinationFormat> = LazyLock::new(KeyCombinationFormat::default);

// A hint in the status bar: the events of a key, and what it does.
pub type KeyHint = (Vec<UserEvent>, String);

// The event triggered by user's key input
// Named in the keybind config like `go_to_top`; `focus_panel_1` is parsed by `parse_user_event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserEvent {
    ForceQuit,
    Quit,
    HelpToggle,
    Cancel,
    NavigateUp,
    NavigateDown,
    NavigateRight,
    NavigateLeft,
    SelectUp,
    SelectDown,
    GoToTop,
    GoToBottom,
    ScrollUp,
    ScrollDown,
    // the mouse wheel or a scrollbar dragged, scrolling the rows shown alone by the rows, down
    // when positive: a list's selection stays, even off them
    #[serde(skip)]
    Wheel(isize),
    PageUp,
    PageDown,
    HalfPageUp,
    HalfPageDown,
    GoToNext,
    GoToPrevious,
    Confirm,
    SwitchPage,
    Search,
    #[serde(skip)]
    FocusPanel(usize),
    ResizeLeft,
    ResizeRight,
    ResizeUp,
    ResizeDown,
    FocusLeft,
    FocusRight,
    FocusUp,
    FocusDown,
    KeysToggle,
    // the main action on what is selected, like lazygit's: staging a file, checking a branch
    // out, applying a stash, toggling a field; each part says which, see `KeyList::meaning`
    Select,
    ToggleSelect,
    // shows the files of a tree in their folders, or as a list of their paths; a diff side by side,
    // or in one column
    ToggleTreeView,
    IncreaseDiffContext,
    DecreaseDiffContext,
    NextFile,
    PreviousFile,
    NextFolder,
    PreviousFolder,
    NextTab,
    PreviousTab,
    Stash,
    Commit,
    Continue,
    Abort,
    Skip,
    Edit,
    ToggleAmend,
    Discard,
    DialogEdit,
    Fetch,
    FetchAll,
    Pull,
    Push,
    Diff,
    Rebase,
    Merge,
    Checkout,
    CherryPick,
    Squash,
    Revert,
    Reset,
    AmendCommit,
    DropCommit,
    CreateTag,
    CreateBranch,
    ActiveBranchOnly,
    ThisBranchOnly,
    CreateRef,
    DeleteRef,
    EditRef,
    DismissNotifications,
    ToggleWrap,
    ToggleWhitespace,
    // the focused panel fills the window, or all the panels show again
    ToggleZoom,
    OpenInBrowser,
    CopyLink,
    NextSection,
    PreviousSection,
    ResetFile,
    SearchTargetToggle,
    SmartCaseToggle,
    FuzzyToggle,
    Refresh,
    ShortCopy,
    FullCopy,
    Ignore,
    CommandLog,
    Blame,
    Timeline,
    OlderCommit,
    NewerCommit,
    GoToParent,
    GoToChild,
    // a key bound to no event, handed on with it for the part to type it, like a search
    #[serde(skip)]
    Unknown,
}

impl UserEvent {
    // Whether it only moves a selection, like the cursor of the files, or the rows shown, like the
    // wheel: what the selection shows
    // may load in the background meanwhile, while the other keys may act on it, so wait for it.
    pub fn moves_selection(self) -> bool {
        matches!(
            self,
            UserEvent::NavigateDown
                | UserEvent::NavigateUp
                | UserEvent::SelectDown
                | UserEvent::SelectUp
                | UserEvent::GoToTop
                | UserEvent::GoToBottom
                | UserEvent::PageDown
                | UserEvent::PageUp
                | UserEvent::HalfPageDown
                | UserEvent::HalfPageUp
                | UserEvent::ScrollDown
                | UserEvent::ScrollUp
                | UserEvent::Wheel(_)
        )
    }

    // Whether it acts at once, never waiting for what loads in the background: esc, which only
    // clears, steps back or closes what is shown, what it closes stopping its loading, and the
    // force quit. A git command running isn't stopped.
    pub fn never_waits(self) -> bool {
        matches!(self, UserEvent::Cancel | UserEvent::ForceQuit)
    }

    // The scope a key of the event is bound in, when the keybind doesn't say: the keys of most
    // events work everywhere, those of the commands of a part of the app in that part only, so
    // the same key can do something else elsewhere. See `Scope`.
    pub fn home_scope(&self) -> Scope {
        match self {
            UserEvent::Diff
            | UserEvent::Rebase
            | UserEvent::Merge
            | UserEvent::Checkout
            | UserEvent::CherryPick
            | UserEvent::Squash
            | UserEvent::Revert
            | UserEvent::Reset
            | UserEvent::AmendCommit
            | UserEvent::DropCommit
            | UserEvent::CreateTag
            | UserEvent::CreateBranch
            | UserEvent::ActiveBranchOnly
            | UserEvent::ThisBranchOnly => Scope::Graph,
            UserEvent::CreateRef
            | UserEvent::DeleteRef
            | UserEvent::EditRef
            | UserEvent::NextSection
            | UserEvent::PreviousSection => Scope::Sidebar,
            UserEvent::NextTab | UserEvent::PreviousTab | UserEvent::ResetFile => Scope::Details,
            UserEvent::OlderCommit | UserEvent::NewerCommit => Scope::FileHistory,
            UserEvent::GoToParent | UserEvent::GoToChild => Scope::CommitList,
            UserEvent::Stash
            | UserEvent::Commit
            | UserEvent::NextFile
            | UserEvent::PreviousFile
            | UserEvent::NextFolder
            | UserEvent::PreviousFolder
            | UserEvent::Continue
            | UserEvent::Abort
            | UserEvent::Skip
            | UserEvent::ToggleAmend
            | UserEvent::Discard => Scope::LocalChanges,
            UserEvent::DialogEdit => Scope::Dialog,
            _ => Scope::Global,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rustfmt::skip]
    #[test]
    fn test_deserialize_keybind() {
        let toml = r#"
            navigate_up = ["k"]
            navigate_down = ["j", "down"]
            navigate_left = ["ctrl-h", "shift-h", "alt-h"]
            navigate_right = ["ctrl-shift-l", "alt-shift-ctrl-l"]
            quit = ["esc", "f12"]
        "#;

        let expected = KeyBind {
            bindings: [
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Char('k'), KeyModifiers::empty())),
                    UserEvent::NavigateUp,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty())),
                    UserEvent::NavigateDown,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Down, KeyModifiers::empty())),
                    UserEvent::NavigateDown,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL)),
                    UserEvent::NavigateLeft,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Char('h'), KeyModifiers::SHIFT)),
                    UserEvent::NavigateLeft,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT)),
                    UserEvent::NavigateLeft,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL | KeyModifiers::SHIFT)),
                    UserEvent::NavigateRight,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT)),
                    UserEvent::NavigateRight,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::Esc, KeyModifiers::empty())),
                    UserEvent::Quit,
                ),
                (
                    (Scope::Global, KeyEvent::new(KeyCode::F(12), KeyModifiers::empty())),
                    UserEvent::Quit,
                ),
            ]
            .into_iter()
            .map(|((scope, key), event)| ((scope, vec![key]), event))
            .collect(),
            set: [
                UserEvent::NavigateUp,
                UserEvent::NavigateDown,
                UserEvent::NavigateLeft,
                UserEvent::NavigateRight,
                UserEvent::Quit,
            ]
            .map(|event| (Scope::Global, event))
            .into_iter()
            .collect(),
        };

        let actual: KeyBind = toml::from_str(toml).unwrap();

        assert_eq!(actual, expected);
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty())
    }

    // Branch only of the commit's branch is bound to no key, unless the config binds one.
    #[test]
    fn test_branch_only_at_commit_is_unbound_until_bound() {
        assert!(!KeyBind::new(None)
            .bound_events()
            .any(|event| event == UserEvent::ThisBranchOnly));
        let custom: KeyBind = toml::from_str("this_branch_only = [\"g\"]").unwrap();
        let keybind = KeyBind::new(Some(custom));
        assert_eq!(
            keybind.event_in(Scope::Graph, &key('g')),
            Some(UserEvent::ThisBranchOnly)
        );
    }

    // Tab's event is named for what it does; the old name is gone, not kept alongside.
    #[test]
    fn test_switch_page_is_named_so() {
        assert_eq!(parse_user_event("switch_page"), Ok(UserEvent::SwitchPage));
        assert!(parse_user_event("ref_list").is_err());
    }

    #[test]
    fn test_schema_lists_the_events_and_scopes() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../config.schema.json")).unwrap();
        let names = |table: &serde_json::Value| -> Vec<String> {
            table["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        let keybind = &schema["properties"]["keybind"];
        let scopes: Vec<&str> = Scope::ALL.iter().map(|scope| scope.name()).collect();
        let (mut tables, events): (Vec<String>, Vec<String>) = names(keybind)
            .into_iter()
            .partition(|name| keybind["properties"][name]["$ref"] == "#/definitions/keybindScope");
        tables.sort();
        let mut expected: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(tables, expected);
        let in_scope = names(&schema["definitions"]["keybindScope"]);
        assert_eq!(events, in_scope);
        // each one an event, each event with a default key there
        for name in &events {
            assert!(parse_user_event(name).is_ok(), "{name} is no event");
        }
        for event in KeyBind::new(None).bound_events() {
            let name = format!("{event:?}");
            let name = name.chars().fold(String::new(), |mut name, c| {
                if c.is_uppercase() && !name.is_empty() {
                    name.push('_');
                }
                name.push(c.to_ascii_lowercase());
                name
            });
            assert!(
                name.starts_with("focus_panel") || events.contains(&name),
                "{name} is not in the schema"
            );
        }
    }

    #[test]
    fn test_keymap_page_shows_the_default_keys() {
        // each row of the page: its scope, its action and its keys, as the defaults bind them
        let page = include_str!("../docs/src/keybindings/keymap.html");
        let attribute = |row: &str, name: &str| -> String {
            let start = row.find(&format!("{name}=\"")).unwrap() + name.len() + 2;
            let value = &row[start..];
            value[..value.find('"').unwrap()].to_string()
        };
        let mut shown: Vec<(String, String, String)> = page
            .split("<li ")
            .filter(|row| row.contains("data-action="))
            .map(|row| {
                let keys = attribute(row, "data-keys");
                (
                    attribute(row, "data-scope"),
                    attribute(row, "data-action"),
                    keys,
                )
            })
            .collect();
        shown.sort();

        let defaults: toml::Table = toml::from_str(DEFAULT_KEY_BIND).unwrap();
        let entry = |scope: &str, name: &str, keys: &toml::Value| {
            let keys: Vec<&str> = keys
                .as_array()
                .unwrap()
                .iter()
                .map(|key| key.as_str().unwrap())
                .collect();
            (scope.to_string(), name.to_string(), keys.join("|"))
        };
        let mut bound = vec![];
        for (name, value) in &defaults {
            match value.as_table() {
                Some(table) => bound.extend(table.iter().map(|(n, keys)| entry(name, n, keys))),
                None => {
                    let scope = parse_user_event(name).unwrap().home_scope();
                    bound.push(entry(scope.name(), name, value));
                }
            }
        }
        // the actions without a key, shown as such, have no default key anywhere
        for (scope, name, keys) in shown.iter().filter(|(_, _, keys)| keys.is_empty()) {
            assert!(!defaults.contains_key(name), "{name} has a key");
            let event = parse_user_event(name).unwrap();
            assert_eq!(event.home_scope().name(), scope);
            bound.push((scope.clone(), name.clone(), keys.clone()));
        }
        bound.sort();
        assert_eq!(shown, bound);
    }

    #[test]
    fn test_docs_list_the_scopes_of_the_events() {
        let docs = include_str!("../docs/src/keybindings/custom-keybindings.md");
        for scope in Scope::ALL {
            assert!(
                docs.contains(&format!("─ {} ", scope.name()))
                    || docs.contains(&format!("─ {}\n", scope.name()))
                    || scope == Scope::Global,
                "{} is not in the tree of the scopes",
                scope.name()
            );
        }
        // the lines from "bound in its own scope:" each end with "in `scope`;"
        let (_, list) = docs.split_once("is bound in its own scope:\n").unwrap();
        let (list, _) = list.split_once("and the others in `global`").unwrap();
        let mut listed = std::collections::HashMap::new();
        for line in list.lines() {
            let (events, scope) = line.rsplit_once(" in `").unwrap();
            let scope = scope.trim_end_matches("`;");
            for name in events.split('`').skip(1).step_by(2) {
                listed.insert(name.to_string(), scope.to_string());
            }
        }
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../config.schema.json")).unwrap();
        for name in schema["definitions"]["keybindScope"]["properties"]
            .as_object()
            .unwrap()
            .keys()
        {
            let scope = parse_user_event(name).unwrap().home_scope();
            let expected = (scope != Scope::Global).then(|| scope.name().to_string());
            assert_eq!(listed.get(name), expected.as_ref(), "the scope of {name}");
        }
    }

    #[test]
    fn test_parse_user_event() {
        assert_eq!(parse_user_event("go_to_top"), Ok(UserEvent::GoToTop));
        assert_eq!(
            parse_user_event("focus_panel_3"),
            Ok(UserEvent::FocusPanel(3))
        );
        let err = parse_user_event("focus_panel_x").unwrap_err();
        assert_eq!(err, "Invalid focus_panel_n format: focus_panel_x");
        let err = parse_user_event("focus_panel_0").unwrap_err();
        assert_eq!(err, "focus_panel_0 is not a panel; panels start at 1");
        assert_eq!(
            parse_user_event("nope"),
            Err("Unknown user event: nope".into())
        );
        // not names of the config
        assert!(parse_user_event("focus_panel").is_err());
        assert!(parse_user_event("unknown").is_err());
    }

    // A key the config names wrongly says which, rather than being left out.
    #[test]
    fn test_invalid_key_in_the_config_is_refused() {
        let refused = |keys: &str| {
            let toml = format!("quit = [{keys}]");
            toml::from_str::<KeyBind>(&toml).unwrap_err().to_string()
        };
        let empty = refused(r#""""#);
        assert!(
            empty.contains(r#""" is not a valid key event: empty"#),
            "{empty}"
        );
        let unknown = refused(r#""ctrl-nokey""#);
        assert!(
            unknown.contains(r#""ctrl-nokey" is not a valid key event"#),
            "{unknown}"
        );
    }

    #[test]
    fn test_key_sequences() {
        let keybind: KeyBind = toml::from_str(
            r#"
            go_to_next = ["] m", "g n"]
            quit = ["q"]
        "#,
        )
        .unwrap();
        let global = |keys: &[KeyEvent]| keybind.resolve(Scope::Global, keys);
        assert_eq!(global(&[key(']')]), SequenceMatch::Partial);
        assert_eq!(
            global(&[key(']'), key('m')]),
            SequenceMatch::Complete(UserEvent::GoToNext)
        );
        assert_eq!(global(&[key(']'), key('x')]), SequenceMatch::None);
        assert_eq!(
            global(&[key('q')]),
            SequenceMatch::Complete(UserEvent::Quit)
        );
        assert_eq!(
            keybind.keys_for_event(Scope::Global, UserEvent::GoToNext),
            vec!["]m", "gn"]
        );
        // the letters of a sequence as they are, and "-" itself
        let default = KeyBind::new(None);
        let keys = |event| default.short_keys(Scope::LocalChanges, &[event]);
        let shown = [UserEvent::NextFile, UserEvent::NextFolder].map(keys);
        assert_eq!(shown, ["]f", "]F"]);
        assert_eq!(keys(UserEvent::DecreaseDiffContext), "-");
        assert_eq!(keys(UserEvent::HalfPageDown), "ctrl-d");

        // a key cannot both start a sequence and do something on its own
        let err = toml::from_str::<KeyBind>(
            r#"
            go_to_next = ["] m"]
            quit = ["]"]
        "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("starts the key sequence"));

        // a custom key of its own replaces the default sequences starting with it, and the other way around
        let custom: KeyBind = toml::from_str(
            r#"quit = ["]"]
            go_to_top = ["g g"]"#,
        )
        .unwrap();
        let mut defaults: KeyBind = toml::from_str(
            r#"go_to_next = ["] m"]
            go_to_top = ["g"]"#,
        )
        .unwrap();
        defaults.merge(custom);
        assert_eq!(
            defaults.resolve(Scope::Global, &[key(']')]),
            SequenceMatch::Complete(UserEvent::Quit)
        );
        assert_eq!(defaults.event_in(Scope::Global, &key('g')), None);
        assert_eq!(
            defaults.resolve(Scope::Global, &[key('g'), key('g')]),
            SequenceMatch::Complete(UserEvent::GoToTop)
        );
    }

    // Keys set for an action replace its default keys, and none disables it, as the docs say:
    // they were added to the defaults, and `[]` changed nothing.
    #[test]
    fn test_custom_keys_replace_the_defaults_of_the_action() {
        let keys = |patch: &str, scope| {
            let keybind = KeyBind::new(Some(toml::from_str(patch).unwrap()));
            keybind.keys_for_event(scope, UserEvent::Confirm)
        };
        assert_eq!(keys("", Scope::Global), ["Enter"]);
        assert_eq!(keys(r#"confirm = ["z"]"#, Scope::Global), ["z"]);
        assert_eq!(keys(r#"confirm = ["z"]"#, Scope::Dialog), ["z"]);
        assert!(keys("confirm = []", Scope::Global).is_empty());
        // a scope's own keys add to those it inherits, which it can't unbind
        let scoped = "[details_pane]\nconfirm = [\"z\"]";
        assert_eq!(keys(scoped, Scope::Global), ["Enter"]);
        assert_eq!(keys(scoped, Scope::DetailsPane), ["Enter", "z"]);
    }

    #[test]
    fn test_keys_named_and_finished_where_the_focus_is() {
        use UserEvent::*;
        let keybind = KeyBind::new(None);
        // y starts copying everywhere, in a diff too
        assert_eq!(keybind.keys_for_event(Scope::CommitList, ShortCopy), ["yy"]);
        assert_eq!(
            keybind.keys_for_event(Scope::DetailsPane, ShortCopy),
            ["yy"]
        );
        assert_eq!(keybind.keys_for_event(Scope::CommitList, CopyLink), ["yl"]);
        assert_eq!(keybind.keys_for_event(Scope::DetailsPane, CopyLink), ["yl"]);
        assert_eq!(
            keybind.short_keys(Scope::FileHistoryPane, &[ShortCopy]),
            "yy"
        );
        // the keys finishing a sequence, in their order
        let next = |scope, first| keybind.continuations(scope, &[key(first)]);
        assert_eq!(
            next(Scope::CommitList, 'y'),
            [
                ("f".to_string(), FullCopy),
                ("l".to_string(), CopyLink),
                ("y".to_string(), ShortCopy)
            ]
        );
        assert_eq!(
            next(Scope::LocalChangesDiff, 'm'),
            [
                ("a".to_string(), Abort),
                ("c".to_string(), Continue),
                ("s".to_string(), Skip)
            ]
        );
        assert_eq!(
            next(Scope::LocalChanges, ']'),
            [("F".to_string(), NextFolder), ("f".to_string(), NextFile)]
        );
        // m merges on the graph, it starts nothing there
        assert!(next(Scope::CommitList, 'm').is_empty());
    }

    #[test]
    fn test_scopes() {
        let keybind: KeyBind = toml::from_str(
            r#"
            discard = ["d"]
            drop_commit = ["d"]
            delete_ref = ["d"]
            quit = ["q"]
            toggle_select = ["v"]
            short_copy = ["y"]
            select = ["space"]
            previous_tab = ["["]
            go_to_previous = ["[ p"]
        "#,
        )
        .unwrap();
        let on = |scope, c| keybind.event_in(scope, &key(c));
        // the same key does something else in each scope, and nothing elsewhere
        assert_eq!(on(Scope::LocalChanges, 'd'), Some(UserEvent::Discard));
        assert_eq!(on(Scope::CommitList, 'd'), Some(UserEvent::DropCommit));
        assert_eq!(on(Scope::Global, 'd'), None);
        // the sidebar overrides the graph's key, and takes its other keys
        assert_eq!(on(Scope::Sidebar, 'd'), Some(UserEvent::DeleteRef));
        // the keys of the whole app work everywhere
        assert_eq!(on(Scope::DetailsPane, 'q'), Some(UserEvent::Quit));
        // around the details too; whether the event works there, they say, see `Keys`
        assert_eq!(on(Scope::Details, 'd'), Some(UserEvent::DropCommit));
        assert_eq!(on(Scope::DetailsPane, 'v'), Some(UserEvent::ToggleSelect));
        assert_eq!(on(Scope::DetailsPane, 'y'), Some(UserEvent::ShortCopy));
        let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::empty());
        assert_eq!(
            keybind.event_in(Scope::DetailsPane, &space),
            Some(UserEvent::Select)
        );
        assert_eq!(on(Scope::LocalChangesDiff, 'd'), Some(UserEvent::Discard));

        // a key of an inner scope comes before a sequence starting with it around it
        assert_eq!(on(Scope::Details, '['), Some(UserEvent::PreviousTab));
        assert_eq!(
            keybind.resolve(Scope::CommitList, &[key('[')]),
            SequenceMatch::Partial
        );
        assert_eq!(
            keybind.resolve(Scope::CommitList, &[key('['), key('p')]),
            SequenceMatch::Complete(UserEvent::GoToPrevious)
        );

        // a key bound around a scope takes over the keys inside it
        let mut merged = keybind.clone();
        merged.merge(toml::from_str(r#"quit = ["d"]"#).unwrap());
        assert_eq!(
            merged.event_in(Scope::CommitList, &key('d')),
            Some(UserEvent::Quit)
        );
        assert_eq!(
            merged.event_in(Scope::Sidebar, &key('d')),
            Some(UserEvent::Quit)
        );

        // a table binds in its scope only
        let mut merged = keybind.clone();
        merged.merge(
            toml::from_str(
                r#"[details_pane]
                quit = ["y"]"#,
            )
            .unwrap(),
        );
        assert_eq!(
            merged.event_in(Scope::DetailsPane, &key('y')),
            Some(UserEvent::Quit)
        );
        assert_eq!(
            merged.event_in(Scope::Details, &key('y')),
            Some(UserEvent::ShortCopy)
        );
        assert!(toml::from_str::<KeyBind>("[nowhere]\nquit = [\"q\"]").is_err());

        // a scope cannot map a key twice
        assert!(toml::from_str::<KeyBind>(
            r#"diff = ["d"]
reset = ["d"]"#
        )
        .is_err());
    }

    #[test]
    fn test_parse_key_event() {
        let key = |code, modifiers| Ok(KeyEvent::new(code, modifiers));
        assert_eq!(
            parse_key_event("ctrl-x"),
            key(KeyCode::Char('x'), KeyModifiers::CONTROL)
        );
        assert_eq!(
            parse_key_event("shift-h"),
            key(KeyCode::Char('H'), KeyModifiers::SHIFT)
        );
        assert_eq!(
            parse_key_event("space"),
            key(KeyCode::Char(' '), KeyModifiers::empty())
        );
        // keys pressed together aren't supported, sequences are: "] m"
        assert!(parse_key_event("a-b").unwrap_err().contains("several keys"));
        assert!(parse_key_event("nope").is_err());
    }

    #[rustfmt::skip]
    #[test]
    fn test_key_event_to_string() {
        let key_event = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::empty());
        assert_eq!(key_event_to_string(key_event), "k");

        let key_event = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty());
        assert_eq!(key_event_to_string(key_event), "j");

        let key_event = KeyEvent::new(KeyCode::Down, KeyModifiers::empty());
        assert_eq!(key_event_to_string(key_event), "Down");

        let key_event = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_string(key_event), "Ctrl-h");

        let key_event = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::SHIFT);
        assert_eq!(key_event_to_string(key_event), "H");

        let key_event = KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT);
        assert_eq!(key_event_to_string(key_event), "H");

        let key_event = KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT);
        assert_eq!(key_event_to_string(key_event), "Shift-Left");

        let key_event = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT);
        assert_eq!(key_event_to_string(key_event), "Alt-h");

        let key_event = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        assert_eq!(key_event_to_string(key_event), "Ctrl-Shift-l");

        let key_event = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT);
        assert_eq!(key_event_to_string(key_event), "Ctrl-Alt-Shift-l");

        let key_event = KeyEvent::new(KeyCode::Esc, KeyModifiers::empty());
        assert_eq!(key_event_to_string(key_event), "Esc");

        let key_event = KeyEvent::new(KeyCode::F(12), KeyModifiers::empty());
        assert_eq!(key_event_to_string(key_event), "F12");
    }
}
