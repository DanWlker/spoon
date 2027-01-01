// The refs sidebar on the graph: its keys, what it selects and what it does to the selected ref.

use super::*;

impl App<'_> {
    // The sidebar is on the graph only, beside the commits or their details.
    pub(super) fn sidebar_shown(&self) -> bool {
        !matches!(self.view, View::LocalChanges(_))
    }

    // How the sidebar shows: on a narrow screen it makes room for the page unless it has the focus.
    pub(super) fn sidebar_mode(&self) -> SidebarMode {
        match self.shell.sidebar_mode {
            SidebarMode::Shown if self.shell.app_status.screen_width < NARROW_WIDTH => {
                SidebarMode::Collapsed
            }
            mode => mode,
        }
    }

    pub(super) fn sidebar_collapsed(&self) -> bool {
        self.sidebar_mode() == SidebarMode::Collapsed
    }

    // The sidebar on the left and the page.
    pub(super) fn split_sidebar(&self, area: Rect) -> [Rect; 2] {
        let width = if !self.sidebar_shown() {
            0
        } else if self.sidebar_collapsed() {
            COLLAPSED_SIDEBAR_WIDTH.min(area.width)
        } else {
            sidebar_width(&self.ctx, area.width)
        };
        let [sidebar, page] =
            Layout::horizontal([Constraint::Length(width), Constraint::Min(0)]).areas(area);
        // the page keeps its place under a sidebar filling the window, not drawn
        match self.ctx.layout.borrow().zoomed {
            None => [sidebar, page],
            Some(ZoomPanel::Sidebar) => [area, page],
            Some(_) => [sidebar, area],
        }
    }

    pub(super) fn handle_sidebar_event(&mut self, event: UserEvent, key: KeyEvent) {
        let keys = self.sidebar_keys();
        if !keys.takes(event) {
            return;
        }
        // space applies a stash, and checks out the other refs, as it does on the graph
        let event = keys.meaning(event);
        match event {
            _ if self.shell.sidebar.handle_move(event) => self.show_sidebar_selection(),
            UserEvent::NavigateRight => {
                self.shell.sidebar.open_node();
                self.show_sidebar_selection();
            }
            UserEvent::NavigateLeft => {
                self.shell.sidebar.close_node();
                self.show_sidebar_selection();
            }
            UserEvent::NextSection | UserEvent::PreviousSection => {
                self.shell
                    .sidebar
                    .select_section(Toward::of(event, UserEvent::NextSection));
                self.show_sidebar_selection();
            }
            UserEvent::Confirm => {
                // a folder opens or closes, else back to the page showing what is selected
                if !self.shell.sidebar.toggle_node() {
                    self.reveal_sidebar_selection();
                    self.blur_sidebar();
                }
            }
            // the picked refs are cleared first
            UserEvent::Cancel if !self.shell.sidebar.picked().is_empty() => {
                self.shell.sidebar.clear_picks();
            }
            UserEvent::Cancel if self.shell.sidebar.query().search().is_some() => {
                self.shell.sidebar.query_mut().clear();
                self.ec.send(AppEvent::ClearStatusLine);
            }
            UserEvent::Cancel => {
                self.blur_sidebar();
            }
            UserEvent::Search => {
                self.shell.sidebar.start_search();
                self.send_sidebar_search_status();
            }
            UserEvent::GoToNext | UserEvent::GoToPrevious => {
                let toward = Toward::of(event, UserEvent::GoToNext);
                self.search_sidebar(SearchDirection::from(toward));
            }
            // on a ref, see `ref_command_applies`
            UserEvent::ToggleSelect => {
                if let Err(err) = self.shell.sidebar.toggle_visual() {
                    self.ec.send(AppEvent::NotifyWarn(err));
                }
            }
            UserEvent::ShortCopy | UserEvent::FullCopy => self.copy_sidebar_ref_name(),
            UserEvent::OpenInBrowser | UserEvent::CopyLink => {
                let target = match self.shell.sidebar.selection() {
                    RefSelection::Ref(NamedRef::Branch(name)) => LinkTarget::Branch(name),
                    RefSelection::Ref(NamedRef::RemoteBranch(name)) => {
                        LinkTarget::RemoteBranch(name)
                    }
                    RefSelection::Ref(NamedRef::Tag(name)) => LinkTarget::Tag(name),
                    RefSelection::Folder(RefSection::Remotes, name) => LinkTarget::Remote(name),
                    _ => return,
                };
                let action = LinkAction::of(event);
                self.ec.send(AppEvent::Link { target, action });
            }
            event @ (UserEvent::CreateRef
            | UserEvent::DeleteRef
            | UserEvent::EditRef
            | UserEvent::Select) => {
                let selection = self.shell.sidebar.selection();
                let picked = self.shell.sidebar.picked();
                if let Some(dialog) = ref_command(self.repository, event, &selection, picked) {
                    self.open_dialog(dialog);
                }
            }
            UserEvent::FocusPanel(_) => {
                // a panel of the page
                self.blur_sidebar();
                self.view.handle_event(event, key);
            }
            event if event.home_scope() == Scope::Graph => self.handle_sidebar_graph_event(event),
            _ => {}
        }
    }

    // The keys of the refs sidebar, see `Keys`: the commands on the selected row (or the picked
    // refs) where they work, see `ref_command_applies`, then moving about.
    pub fn register_sidebar_keys(k: &mut Keys<Self>) {
        use RefSection::*;
        use UserEvent::*;
        let applies = |event| move |app: &Self| app.sidebar_command_applies(event);
        let picks = |app: &Self| !app.shell.sidebar.picked().is_empty();
        let searched = |app: &Self| app.shell.sidebar.query().search().is_some();
        let on_stash = |app: &Self| {
            app.shell.sidebar.picked().section() == Some(Stashes)
                || matches!(app.shell.sidebar.selection(), RefSelection::Stash(_))
        };
        k.add(
            &[Cancel],
            "clear picks",
            "Clear the picked refs, then the search, else back to the page",
        )
        .when(picks);
        k.add(
            &[CreateRef],
            "new remote",
            "New remote, on a remote or in the remotes without any",
        )
        .when(applies(CreateRef));
        k.add(
            &[EditRef],
            "rename/upstream",
            "Rename the branch or change its upstream; edit the remote",
        )
        .when(applies(EditRef))
        .short(|app| match app.shell.sidebar.selection() {
            RefSelection::Folder(..) => "edit remote".into(),
            _ => "rename/upstream".into(),
        });
        let availability = |app: &Self, event| match app.sidebar_command_applies(event) {
            false => Availability::Off,
            true if !app.sidebar_command_works(event) => Availability::Warns,
            true => Availability::Works,
        };
        k.add_where(
            &[DeleteRef],
            "delete",
            "Delete the branches or tags, drop the stashes; remove the remote",
            move |app| availability(app, DeleteRef),
        )
        .short(|app| if on_stash(app) { "drop" } else { "delete" }.into());
        k.add(&[Select], "apply", "Apply the stash")
            .when(|app| on_stash(app) && app.sidebar_command_applies(Select));
        // the picked refs aren't commits, see `ref_command_applies`
        register_graph_commands(
            k,
            availability,
            |_| false,
            |app| app.repository.operation_in_progress().is_some(),
        );
        k.add(
            &[ToggleSelect],
            "select",
            "Select the refs from the first to the selected one, of one kind",
        )
        .when(applies(ToggleSelect))
        .short(|app| {
            if app.shell.sidebar.is_visual() {
                "end select"
            } else {
                "select"
            }
            .into()
        });
        k.add(
            &[ThisBranchOnly],
            "this branch only",
            "Show only the commits of the selected branch or remote branch, or all again",
        )
        .when(applies(ThisBranchOnly));
        k.add(
            &[ShortCopy],
            "copy name",
            "Copy the names of the picked refs, or the selected one",
        )
        .when(applies(ShortCopy));
        k.add(
            &[OpenInBrowser],
            "open in browser",
            "Open the branch (or a new pull request), the remote branch, tag or remote on the web host",
        )
        .when(applies(OpenInBrowser));
        k.add(
            &[CopyLink],
            "copy link",
            "Copy the link of the branch, remote branch, tag or remote",
        )
        .when(applies(CopyLink));
        k.add(
            &[Confirm],
            "open",
            "Open/close a node, else back to the page",
        )
        .moves(|_| true);
        k.add(
            &[Cancel],
            "clear search",
            "Clear the picked refs, then the search, else back to the page",
        )
        .when(move |app| !picks(app) && searched(app));
        k.add(
            &[Cancel],
            "back",
            "Clear the picked refs, then the search, else back to the page",
        )
        .when(move |app| !picks(app) && !searched(app));
        k.add(&[Search], "search", "Search the refs");
        k.quiet(&[GoToNext, GoToPrevious], "Go to the next/previous match")
            .when(searched);
        register_moving_keys(k, |_| true, "Move down/up");
        k.quiet(&[SelectDown, SelectUp], "Move down/up");
        k.quiet(&[NavigateRight, NavigateLeft], "Open/close the node");
        k.add(
            &[NextSection, PreviousSection],
            "tab",
            "Show the next/previous tab",
        );
        k.quiet(&[FocusPanel(2), FocusPanel(3)], "Focus a panel of the page");
    }

    pub(super) fn sidebar_keys(&self) -> KeyList {
        if self.shell.sidebar.query().is_editing() {
            return typing_keys(self.ctx.search_options.get(), SearchKind::Names);
        }
        let mut keys = Keys::of(self);
        Self::register_sidebar_keys(&mut keys);
        keys.list()
    }

    // Goes to the match of the sidebar's search in `direction`, telling how it went.
    pub(super) fn search_sidebar(&mut self, direction: SearchDirection) {
        self.shell
            .sidebar
            .search(direction, self.ctx.search_options.get());
        self.show_sidebar_selection();
        self.send_sidebar_search_status();
    }

    pub(super) fn send_sidebar_search_status(&self) {
        let sidebar = &self.shell.sidebar;
        let options = self.ctx.search_options.get();
        let status = query_or_search_status(&self.ctx, sidebar.query(), SearchKind::Names, || {
            sidebar.search_outcome(options)
        });
        self.ec.send(status);
    }

    // Whether a command applying on the sidebar row goes through too, see `ref_command_applies`:
    // none moving to or deleting the checked-out branch, those of the graph as on the ref's commit
    // (see `commit_command_works`), checking out a tag or another branch at it still.
    fn sidebar_command_works(&self, event: UserEvent) -> bool {
        use UserEvent::*;
        if !self.shell.sidebar.picked().is_empty() {
            return true;
        }
        let selection = self.shell.sidebar.selection();
        let current = match &selection {
            RefSelection::Ref(NamedRef::Branch(name)) => {
                self.repository.current_branch().as_ref() == Some(name)
            }
            _ => false,
        };
        match event {
            Checkout | Merge | Rebase | DeleteRef if current => false,
            Checkout | DeleteRef => true,
            event if event.home_scope() == Scope::Graph => self
                .sidebar_commit()
                .is_none_or(|commit| commit_command_works(self.repository, event, &[commit])),
            _ => true,
        }
    }

    // The commit of the ref selected in the sidebar, or of the detached HEAD.
    fn sidebar_commit(&self) -> Option<CommitHash> {
        match self.shell.sidebar.selection() {
            RefSelection::Stash(_) => None,
            _ => self.sidebar_target(),
        }
    }

    // The commit of the row selected in the sidebar: a ref's, a stash's or the detached HEAD.
    pub(super) fn sidebar_target(&self) -> Option<CommitHash> {
        match self.shell.sidebar.selection() {
            RefSelection::Ref(named) => self.repository.ref_target(&named).cloned(),
            RefSelection::Stash(name) => self
                .repository
                .stash(&name)
                .map(|(_, commit)| commit.clone()),
            RefSelection::DetachedHead => self.repository.head_commit(),
            _ => None,
        }
    }

    // Whether the event does something on the selected row of the sidebar, see
    // `ref_command_applies`.
    fn sidebar_command_applies(&self, event: UserEvent) -> bool {
        if event == UserEvent::ToggleSelect && self.shell.sidebar.is_visual() {
            return true;
        }
        let selection = self.shell.sidebar.selection();
        let picked = self.shell.sidebar.picked();
        ref_command_applies(self.repository, event, &selection, picked)
    }

    // Focuses the sidebar where the page has one, growing it back when collapsed.
    pub(super) fn focus_sidebar(&mut self) {
        if self.sidebar_shown() {
            self.shell.sidebar_mode = SidebarMode::Focused;
            self.view.blur();
        }
    }

    // Gives the focus back to the page from the sidebar.
    pub(super) fn blur_sidebar(&mut self) {
        if self.shell.sidebar_mode == SidebarMode::Focused {
            self.shell.sidebar_mode = SidebarMode::Shown;
        }
    }

    // Shows the selected ref on the graph as the sidebar moves, when `ui.refs.follow` is on.
    pub(super) fn show_sidebar_selection(&mut self) {
        if self.ctx.ui_config.refs.follow {
            self.select_sidebar_selection();
        }
    }

    // Shows the selected ref on the graph; the commit details stay open, showing its commit.
    fn select_sidebar_selection(&mut self) {
        if self.loads_older_commits() {
            // selected once loaded
            self.shell.reveal = self
                .sidebar_target()
                .filter(|target| self.repository.commit(target).is_none());
        }
        let Some(name) = self.shell.sidebar.selected_git_name() else {
            return;
        };
        match &mut self.view {
            View::List(view) => view.select_ref(&name),
            View::Detail(view) => view.select_ref(&name),
            _ => {}
        }
    }

    // Shows the selected ref on the graph like `select_sidebar_selection`, unfolding the merges
    // hiding its commit first: the commit is selected once the graph is laid out again.
    pub(super) fn reveal_sidebar_selection(&mut self) {
        let target = self.sidebar_target();
        let hiding = target
            .as_ref()
            .map(|target| merges_hiding(self.repository, &self.shell.folded_merges, target))
            .unwrap_or_default();
        if hiding.is_empty() {
            self.select_sidebar_selection();
            return;
        }
        for merge in &hiding {
            self.shell.folded_merges.remove(merge);
        }
        self.shell.reveal = target;
        self.regraph_if_stale();
    }

    fn copy_sidebar_ref_name(&self) {
        let picked = self.shell.sidebar.picked();
        if !picked.is_empty() {
            self.ec
                .send(AppEvent::copy("Ref Names", picked.names().join("\n")));
            return;
        }
        let (name, value) = match self.shell.sidebar.selection() {
            RefSelection::Ref(NamedRef::Branch(branch) | NamedRef::RemoteBranch(branch)) => {
                ("Branch Name", branch)
            }
            RefSelection::Ref(NamedRef::Tag(tag)) => ("Tag Name", tag),
            _ => return,
        };
        self.ec.send(AppEvent::copy(name, value));
    }

    // What a fetch or push is set to from the focused sidebar: fetching the remote of the branch,
    // remote branch or remote selected, pushing the branch; None elsewhere, where it starts from
    // the checked-out branch.
    pub(super) fn sidebar_remote_from(
        &self,
        action: RemoteAction,
        info: &RemoteInfo,
    ) -> Option<RemoteFrom> {
        if !self.shell.sidebar_focused() {
            return None;
        }
        let remote = match self.shell.sidebar.selection() {
            RefSelection::Ref(NamedRef::Branch(branch)) if action == RemoteAction::Push => {
                return Some(RemoteFrom::Branch(branch));
            }
            RefSelection::Ref(NamedRef::Branch(branch)) => {
                info.default_remote(Some(&branch)).cloned()
            }
            RefSelection::Ref(NamedRef::RemoteBranch(name)) => {
                RemoteBranch::parse(&info.remotes, &name).map(|branch| branch.remote)
            }
            RefSelection::Folder(RefSection::Remotes, name) => Some(name),
            _ => None,
        };
        remote
            .filter(|_| action == RemoteAction::Fetch)
            .map(RemoteFrom::Remote)
    }

    // The fetch, pull and push in the menu of the sidebar row, where they work: fetch on a branch,
    // remote branch or remote, push on a branch, pull on the checked-out one.
    pub(super) fn sidebar_remote_entries(&self, scope: Scope) -> Vec<MenuEntry> {
        if !self.shell.sidebar_focused() {
            return vec![];
        }
        let info = self.repository.remote_info();
        let current = matches!(
            self.shell.sidebar.selection(),
            RefSelection::Ref(NamedRef::Branch(branch)) if info.current_branch.as_ref() == Some(&branch)
        );
        let applies = |event| match event {
            UserEvent::Fetch => self
                .sidebar_remote_from(RemoteAction::Fetch, &info)
                .is_some(),
            UserEvent::Push => self
                .sidebar_remote_from(RemoteAction::Push, &info)
                .is_some(),
            UserEvent::Pull => current,
            _ => false,
        };
        let app_keys = self.app_keys();
        [UserEvent::Fetch, UserEvent::Pull, UserEvent::Push]
            .into_iter()
            .filter(|event| applies(*event))
            .filter_map(|event| {
                let (_, action) = app_keys
                    .hints()
                    .into_iter()
                    .find(|(events, _)| events.contains(&event))?;
                let keys = self.ctx.short_keys(scope, &[event]);
                Some(MenuEntry {
                    event,
                    label: KeyLabel::new(keys, action),
                })
            })
            .collect()
    }

    // The commands of the commit graph on the branch, remote branch or tag selected in the
    // sidebar, see `ref_graph_command`.
    fn handle_sidebar_graph_event(&mut self, event: UserEvent) {
        // the current branch's, wherever
        if event == UserEvent::ActiveBranchOnly {
            return self.handle_graph_event(event);
        }
        if self.refused_while_diffing(event) {
            return;
        }
        if event == UserEvent::ThisBranchOnly {
            // a branch or remote branch, see `ref_command_applies`
            if let RefSelection::Ref(branch) = self.shell.sidebar.selection() {
                self.toggle_branch_only(Some(branch));
            }
            return;
        }
        if event == UserEvent::Diff {
            let selection = self.shell.sidebar.selection();
            // there are some, see `ref_command_applies`
            let Some(refs) = diff_refs(&selection, self.shell.sidebar.picked()) else {
                return;
            };
            match self.sidebar_compare(&refs) {
                Ok(compare) => self.request_ref_compare(compare),
                Err(err) => self.ec.send(AppEvent::NotifyError(err)),
            }
            return;
        }
        // a branch, remote branch or tag, see `ref_command_applies`; or the row of a detached
        // HEAD, its commit
        let selected = match self.shell.sidebar.selection() {
            RefSelection::Ref(named) => named,
            RefSelection::DetachedHead => {
                if let Head::Detached { target } = self.repository.head() {
                    let command = graph_command(self.repository, event, target.clone(), vec![]);
                    self.run_graph_command(command);
                }
                return;
            }
            _ => return,
        };
        let Some(target) = self.sidebar_commit() else {
            return;
        };
        let command = ref_graph_command(self.repository, event, &selected, target);
        self.run_graph_command(command);
    }

    // The refs to diff from the sidebar: the two picked ones, else HEAD and the picked or
    // selected one.
    fn sidebar_compare(&self, refs: &[NamedRef]) -> Result<Compare, String> {
        let head = || {
            self.repository
                .current_branch()
                .map_or(Rev::Head, |branch| Rev::Ref(NamedRef::Branch(branch)))
        };
        let (base, target) = match refs {
            [one] => (head(), Rev::Ref(one.clone())),
            [one, two] => (Rev::Ref(one.clone()), Rev::Ref(two.clone())),
            more => return Err(format!("Diff compares two refs, {} are picked", more.len())),
        };
        if base == target {
            return Err(format!(
                "{} is checked out, there is nothing to compare",
                base.shown()
            ));
        }
        Ok(Compare { base, target })
    }
}
