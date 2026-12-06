use std::collections::{BTreeMap, BTreeSet};

use octoii_core::{
    BlockReason, DriverKind, ProcId, ProcKind, ProcRecord, ProcState, SessionRecord,
    TerminalActivity, TerminalMetadata, TerminalProgramState, TerminalProgramStatus,
    TerminalProgress, TerminalProgressState, TerminalShellBoundary, WorkspaceId,
};

use super::*;

const LOCAL: HostId = HostId([1; 32]);
const REMOTE: HostId = HostId([2; 32]);
const EMPTY: HostId = HostId([3; 32]);
const FIRST: SessionId = SessionId([1; 16]);
const OTHER: SessionId = SessionId([2; 16]);
const VPS: SessionId = SessionId([3; 16]);
const IDLE: SessionId = SessionId([4; 16]);
const HOSTS: &[(HostId, &str)] = &[(LOCAL, "laptop"), (REMOTE, "vps"), (EMPTY, "idle host")];
const WORKSPACES: &[Workspace<'static>] = &[
    Workspace {
        host: LOCAL,
        id: WorkspaceId([1; 16]),
        title: "octoii",
        cwd: "/work/octoii",
    },
    Workspace {
        host: LOCAL,
        id: WorkspaceId([2; 16]),
        title: "scratch",
        cwd: "/work/scratch",
    },
    Workspace {
        host: REMOTE,
        id: WorkspaceId([3; 16]),
        title: "release",
        cwd: "/srv/release",
    },
    Workspace {
        host: EMPTY,
        id: WorkspaceId([4; 16]),
        title: "archive",
        cwd: "/archive",
    },
];

#[derive(Clone)]
struct Fixture {
    sequence: u64,
    sessions: Vec<SessionRecord>,
    procs: Vec<ProcRecord>,
    terminal: BTreeMap<ProcInstance, TerminalPresentation>,
}

impl Fixture {
    fn new() -> Self {
        let sessions = [
            (FIRST, "Untitled session"),
            (OTHER, "Scratch"),
            (VPS, "Release"),
            (IDLE, "Idle"),
        ]
        .into_iter()
        .zip(WORKSPACES)
        .map(|((id, title), workspace)| SessionRecord {
            id,
            workspace: workspace.id,
            title: title.into(),
            created_ms: 0,
        })
        .collect();
        Self {
            sequence: 1,
            sessions,
            procs: Vec::new(),
            terminal: BTreeMap::new(),
        }
    }

    fn catalog(&self) -> Catalog<'_> {
        Catalog {
            sequence: self.sequence,
            hosts: HOSTS,
            workspaces: WORKSPACES,
            sessions: &self.sessions,
            procs: &self.procs,
            terminal: &self.terminal,
        }
    }

    fn add(&mut self, host: HostId, session: SessionId, id: u8, state: ProcState) -> ProcInstance {
        let proc = ProcRecord {
            id: ProcId([id; 16]),
            instance_gen: 1,
            display_ref: format!("p{id}"),
            name: None,
            depth: 0,
            budget: Default::default(),
            isolation: Default::default(),
            session_id: session,
            kind: ProcKind::Agent,
            spawned_by: None,
            host,
            driver: DriverKind::default(),
            provider_binding: None,
            account_source: Default::default(),
            access_mode: AccessMode::Auto,
            work_mode: WorkMode::Execute,
            state,
            cwd_hint: String::new(),
            created_ms: u64::from(id),
            exited_ms: None,
        };
        let instance = proc.instance();
        self.procs.push(proc);
        instance
    }
}

fn blocked(note: &str) -> ProcState {
    ProcState::Blocked {
        reason: BlockReason::Terminal,
        summary: note.into(),
    }
}

fn content(session: SessionId, title: &str) -> PaneContent {
    let kind = BlockKind::Artifact(title.into());
    PaneContent {
        block: BlockRef::for_kind(session, &kind),
        kind,
        title: title.into(),
        instance: None,
        cwd: None,
    }
}

fn run(window: &mut WindowState, fixture: &Fixture, action: Action) -> Option<HostEffect> {
    window
        .dispatch(fixture.catalog(), &mut BTreeMap::new(), action)
        .unwrap()
}

fn open(
    window: &mut WindowState,
    fixture: &Fixture,
    host: HostId,
    session: SessionId,
    content: PaneContent,
) -> PaneId {
    let HostEffect::FocusBlock { pane, .. } = window
        .open_layout(
            fixture.catalog(),
            host,
            session,
            None,
            LayoutSpec::Leaf(content),
        )
        .unwrap()
    else {
        panic!("expected pane focus")
    };
    pane
}

fn items<'a>(groups: &'a [HostGroup<'_>]) -> Vec<&'a NavItem> {
    groups
        .iter()
        .flat_map(|host| &host.workspaces)
        .flat_map(|workspace| &workspace.items)
        .collect()
}

#[test]
fn navigation_has_one_row_per_tab_or_unmounted_proc_and_radar_prunes_in_place() {
    let mut fixture = Fixture::new();
    let needs_review = fixture.add(LOCAL, FIRST, 1, blocked("Needs\n review"));
    fixture.add(LOCAL, OTHER, 2, ProcState::Idle);
    let passing = fixture.add(LOCAL, FIRST, 3, ProcState::Running);
    fixture.add(
        REMOTE,
        VPS,
        4,
        ProcState::Failed {
            reason: "Deploy failed".into(),
        },
    );
    fixture.add(EMPTY, IDLE, 5, ProcState::Idle);
    let catalog = fixture.catalog();
    let mut window = WindowState::default();
    let review = open(
        &mut window,
        &fixture,
        LOCAL,
        FIRST,
        catalog.content(catalog.process(LOCAL, needs_review).unwrap()),
    );
    let tab = window.active_layout().unwrap().session;
    run(
        &mut window,
        &fixture,
        Action::SplitRight {
            content: catalog.content(catalog.process(LOCAL, passing).unwrap()),
        },
    );
    let working = window.focused_pane().unwrap().id;
    let all = window.navigation(catalog, &RadarFilter::default());
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].workspaces.len(), 2);
    assert_eq!(items(&all).len(), 4);
    assert_eq!(
        all[0].workspaces[0].items[0].target,
        NavTarget::Session {
            session: tab,
            pane: working
        }
    );

    run(&mut window, &fixture, Action::RadarToggle);
    let filtered = window.navigation(
        catalog,
        &RadarFilter {
            statuses: BTreeSet::from([RadarStatus::Blocked, RadarStatus::Error]),
            query: String::new(),
        },
    );
    assert_eq!(
        filtered.iter().map(|host| host.id).collect::<Vec<_>>(),
        [LOCAL, REMOTE]
    );
    assert_eq!(filtered[0].workspaces.len(), 1);
    let listed = items(&filtered);
    assert_eq!(
        listed[0].target,
        NavTarget::Session {
            session: tab,
            pane: review
        }
    );
    assert_eq!(listed[0].summary, "Needs review");
    assert_eq!(listed[1].status, RadarStatus::Error);
    assert_eq!(catalog.radar_counts().active(), 3);
    let matched = window.navigation(
        catalog,
        &RadarFilter {
            statuses: BTreeSet::from([RadarStatus::Blocked]),
            query: "laptop review".into(),
        },
    );
    assert_eq!(items(&matched).len(), 1);
    assert!(
        window
            .navigation(
                catalog,
                &RadarFilter {
                    statuses: BTreeSet::new(),
                    query: "missing".into()
                }
            )
            .is_empty()
    );

    run(&mut window, &fixture, Action::AllTabs);
    let overview = window.navigation(catalog, &RadarFilter::default());
    assert_eq!(items(&overview).len(), 1);
    assert_eq!(items(&overview)[0].session, FIRST);
}

#[test]
fn radar_edges_compare_borrowed_publications_and_ignore_stale_instances() {
    let mut fixture = Fixture::new();
    let instance = fixture.add(LOCAL, FIRST, 7, ProcState::Running);
    let before = fixture.clone();
    fixture.sequence += 1;
    fixture.terminal.insert(
        instance,
        TerminalPresentation {
            activity: TerminalActivity {
                target: instance,
                session: FIRST,
                metadata: TerminalMetadata {
                    status: Some(TerminalProgramStatus {
                        state: TerminalProgramState::Blocked,
                        summary: "approval\nrequest".into(),
                    }),
                    ..TerminalMetadata::default()
                },
                boundary: None,
            },
            notice: None,
        },
    );
    let now = fixture.catalog();
    let expected = HostEffect::Notify {
        host: LOCAL,
        instance,
        status: RadarStatus::Blocked,
        summary: "Blocked".into(),
    };
    assert_eq!(
        radar_notifications(Some(before.catalog()), now, None),
        [expected]
    );
    assert!(radar_notifications(None, now, None).is_empty());
    assert!(radar_notifications(Some(now), now, None).is_empty());
    assert!(radar_notifications(Some(now), before.catalog(), None).is_empty());
    assert!(radar_notifications(Some(before.catalog()), now, Some((LOCAL, instance))).is_empty());

    let previous = fixture.clone();
    fixture.sequence += 1;
    fixture.procs[0].state = ProcState::Exited { code: Some(0) };
    assert_eq!(
        fixture.catalog().status(&fixture.procs[0]),
        RadarStatus::Done
    );
    assert!(matches!(
        radar_notifications(Some(previous.catalog()), fixture.catalog(), None).as_slice(),
        [HostEffect::Notify {
            status: RadarStatus::Done,
            ..
        }]
    ));
    let stale = fixture.procs[0].clone();
    fixture.procs[0].instance_gen += 1;
    fixture.procs[0].state = ProcState::Running;
    fixture.procs.push(stale);
    let counts = fixture.catalog().radar_counts();
    assert_eq!(counts.working, 1);
    assert_eq!(counts.blocked + counts.done, 0);
}

#[test]
fn chrome_modes_route_the_left_button_and_radar_to_a_single_surface() {
    let fixture = Fixture::new();
    let mut window = WindowState::default();
    let left = window.chrome().left_button().unwrap();
    assert_eq!(run(&mut window, &fixture, left), None);
    assert_eq!(window.overlay(), Some(Overlay::AllTabs));
    run(&mut window, &fixture, Action::RadarToggle);
    assert_eq!(window.overlay(), Some(Overlay::Radar));
    run(&mut window, &fixture, Action::LayoutToggle);
    assert_eq!(window.overlay(), None);
    assert_eq!(
        window.chrome(),
        ChromeMode::Sidebar {
            collapsed: false,
            radar_only: false
        }
    );
    let left = window.chrome().left_button().unwrap();
    run(&mut window, &fixture, left);
    assert_eq!(
        window.chrome(),
        ChromeMode::Sidebar {
            collapsed: true,
            radar_only: false
        }
    );
    run(&mut window, &fixture, Action::RadarToggle);
    assert_eq!(
        window.chrome(),
        ChromeMode::Sidebar {
            collapsed: false,
            radar_only: true
        }
    );
    assert_eq!(window.overlay(), None);
    run(&mut window, &fixture, Action::FocusToggle);
    run(&mut window, &fixture, Action::FocusFollow { enabled: true });
    assert_eq!(window.chrome(), ChromeMode::Focus { follow: true });
    assert_eq!(window.chrome().left_button(), None);
    run(&mut window, &fixture, Action::RadarToggle);
    assert_eq!(window.overlay(), None);
    run(&mut window, &fixture, Action::FocusToggle);
    assert_eq!(
        window.chrome(),
        ChromeMode::Sidebar {
            collapsed: false,
            radar_only: true
        }
    );
    run(&mut window, &fixture, Action::Activity);
    assert_eq!(window.overlay(), Some(Overlay::Radar));
    run(&mut window, &fixture, Action::Activity);
    assert_eq!(window.overlay(), None);
}

#[test]
fn escape_dismisses_overlay_then_peek_then_zoom() {
    let fixture = Fixture::new();
    let mut window = WindowState::default();
    let pane = open(
        &mut window,
        &fixture,
        LOCAL,
        FIRST,
        content(FIRST, "Report"),
    );
    run(&mut window, &fixture, Action::Zoom);
    window
        .show_peek(
            fixture.catalog(),
            Peek {
                host: LOCAL,
                content: content(FIRST, "Preview"),
            },
        )
        .unwrap();
    run(&mut window, &fixture, Action::QuickSwitch);
    run(&mut window, &fixture, Action::GoToAnything);
    assert_eq!(window.overlay(), Some(Overlay::GoToAnything));
    run(&mut window, &fixture, Action::Escape);
    assert_eq!(window.overlay(), None);
    assert!(window.peek().is_some());
    run(&mut window, &fixture, Action::Escape);
    assert!(window.peek().is_none());
    assert_eq!(window.zoomed_pane(), Some(pane));
    run(&mut window, &fixture, Action::Escape);
    assert_eq!(window.zoomed_pane(), None);
}

#[test]
fn split_operations_restore_exact_layout_and_do_not_overwrite_other_windows() {
    let fixture = Fixture::new();
    let mut window = WindowState::default();
    let mut other = WindowState::default();
    let other_pane = open(
        &mut other,
        &fixture,
        LOCAL,
        FIRST,
        content(FIRST, "Other window"),
    );
    run(&mut other, &fixture, Action::Zoom);
    let a = open(&mut window, &fixture, LOCAL, FIRST, content(FIRST, "A"));
    run(
        &mut window,
        &fixture,
        Action::SplitRight {
            content: content(FIRST, "B"),
        },
    );
    let b = window.focused_pane().unwrap().id;
    run(
        &mut window,
        &fixture,
        Action::SplitDown {
            content: content(FIRST, "C"),
        },
    );
    let c = window.focused_pane().unwrap().id;
    assert!(window.pane_dimmed(a));
    run(
        &mut window,
        &fixture,
        Action::Resize {
            anchor: c,
            ratio: SplitRatio::new(6_000).unwrap(),
        },
    );
    let spec = window.active_layout().unwrap().tree.layout_spec();
    assert!(
        matches!(spec, LayoutSpec::Horizontal { ref second, .. } if matches!(second.as_ref(),
        LayoutSpec::Vertical { ratio, .. } if ratio.basis_points() == 6_000))
    );
    assert_eq!(other.zoomed_pane(), Some(other_pane));
    assert_eq!(other.focused_pane().unwrap().id, other_pane);
    other
        .open_layout(fixture.catalog(), LOCAL, FIRST, None, spec.clone())
        .unwrap();
    assert_eq!(other.active_layout().unwrap().tree.layout_spec(), spec);
    assert_eq!(other.open_sessions(), &[FIRST]);
    assert_eq!(other.layouts().len(), 1);

    run(&mut window, &fixture, Action::Balance);
    run(
        &mut window,
        &fixture,
        Action::Swap {
            first: a,
            second: b,
        },
    );
    let tab = window.active_layout().unwrap().session;
    run(
        &mut window,
        &fixture,
        Action::Activate {
            target: NavTarget::Session {
                session: tab,
                pane: b,
            },
        },
    );
    run(&mut window, &fixture, Action::Zoom);
    let before = window.active_layout().unwrap().tree.clone();
    assert_eq!(run(&mut window, &fixture, Action::ClosePane), None);
    assert!(window.active_layout().unwrap().tree.pane(b).is_none());
    assert!(window.zoomed_pane().is_none());
    assert!(
        matches!(run(&mut window, &fixture, Action::UndoClose), Some(HostEffect::FocusBlock { pane, .. }) if pane == b)
    );
    assert_eq!(window.active_layout().unwrap().tree, before);
    assert!(
        matches!(run(&mut window, &fixture, Action::FocusNext), Some(HostEffect::FocusBlock { pane, .. }) if pane == a)
    );
    assert!(
        matches!(run(&mut window, &fixture, Action::FocusPrevious), Some(HostEffect::FocusBlock { pane, .. }) if pane == b)
    );
    assert_eq!(other.active_layout().unwrap().tree.layout_spec(), spec);
}

#[test]
fn live_close_detaches_idle_close_is_local_and_history_is_bounded() {
    let mut fixture = Fixture::new();
    let live = fixture.add(LOCAL, FIRST, 8, blocked("Approval"));
    let mut window = WindowState::default();
    let terminal = fixture.catalog().content(&fixture.procs[0]);
    let pane = open(&mut window, &fixture, LOCAL, FIRST, terminal);
    window.scroll_changed(pane, false).unwrap();
    assert_eq!(
        run(&mut window, &fixture, Action::ClosePane),
        Some(HostEffect::DetachPane {
            pane,
            host: LOCAL,
            instance: live
        })
    );
    assert!(window.layouts().is_empty());
    assert_eq!(window.closed_count(), 1);
    run(&mut window, &fixture, Action::UndoClose);
    assert!(!window.focused_pane().unwrap().scroll.follow_tail);
    fixture.procs[0].state = ProcState::Idle;
    assert_eq!(run(&mut window, &fixture, Action::ClosePane), None);

    let mut ids = Vec::new();
    for index in 0..=CLOSED_HISTORY_LIMIT {
        ids.push(open(
            &mut window,
            &fixture,
            LOCAL,
            FIRST,
            content(FIRST, &format!("Tab {index}")),
        ));
        run(&mut window, &fixture, Action::ClosePane);
    }
    assert_eq!(window.closed_count(), CLOSED_HISTORY_LIMIT);
    for &expected in ids[1..].iter().rev() {
        assert!(
            matches!(run(&mut window, &fixture, Action::UndoClose), Some(HostEffect::FocusBlock { pane, .. }) if pane == expected)
        );
    }
    assert_eq!(run(&mut window, &fixture, Action::UndoClose), None);
}

#[test]
fn background_peek_promotes_then_activates_exact_pane_and_stale_instance_is_rejected() {
    let mut fixture = Fixture::new();
    let instance = fixture.add(REMOTE, VPS, 7, blocked("Review"));
    let mut window = WindowState::default();
    let local = open(&mut window, &fixture, LOCAL, FIRST, content(FIRST, "Local"));
    open(&mut window, &fixture, REMOTE, VPS, content(VPS, "Remote"));
    let remote_tab = window.active_layout().unwrap().session;
    let local_tab = window.layouts()[0].session;
    run(
        &mut window,
        &fixture,
        Action::Activate {
            target: NavTarget::Session {
                session: local_tab,
                pane: local,
            },
        },
    );
    run(&mut window, &fixture, Action::Zoom);
    let target = NavTarget::Proc {
        host: REMOTE,
        instance,
    };
    assert_eq!(
        run(&mut window, &fixture, Action::Activate { target }),
        None
    );
    assert_eq!(window.focused_pane().unwrap().id, local);
    assert_eq!(window.zoomed_pane(), Some(local));
    assert_eq!(window.peek().unwrap().content.instance, Some(instance));
    let promoted = run(&mut window, &fixture, Action::PromoteSplit).unwrap();
    assert_eq!(window.active_layout().unwrap().session, remote_tab);
    assert_eq!(window.active_layout().unwrap().tree.panes().len(), 2);
    assert!(window.zoomed_pane().is_none() && window.peek().is_none());
    assert_eq!(
        run(&mut window, &fixture, Action::Activate { target }),
        Some(promoted)
    );

    for address in [
        "p7".to_owned(),
        "vps/p7".to_owned(),
        window.focused_pane().unwrap().content.block.to_string(),
    ] {
        run(
            &mut window,
            &fixture,
            Action::OpenPeek {
                target: address.parse().unwrap(),
            },
        );
        assert_eq!(window.peek().unwrap().content.instance, Some(instance));
        run(&mut window, &fixture, Action::ClosePeek);
    }
    run(
        &mut window,
        &fixture,
        Action::OpenPeek {
            target: "vps/p7".parse().unwrap(),
        },
    );
    fixture.procs[0].instance_gen += 1;
    assert_eq!(
        window.dispatch(fixture.catalog(), &mut BTreeMap::new(), Action::PromoteTab),
        Err(ActionError::UnknownTarget)
    );
    assert_eq!(window.layouts().len(), 2);
}

#[test]
fn mode_presets_and_new_tabs_use_the_current_workspaces_preferences_and_directory() {
    let mut fixture = Fixture::new();
    let mut window = WindowState::default();
    let mut prefs = BTreeMap::<WorkspaceId, WorkspacePrefs>::new();
    let instance = fixture.add(LOCAL, FIRST, 1, ProcState::Running);
    fixture.procs[0].access_mode = AccessMode::Ask;
    fixture.terminal.insert(
        instance,
        TerminalPresentation {
            activity: TerminalActivity {
                target: instance,
                session: FIRST,
                metadata: TerminalMetadata {
                    cwd: Some("/work/live".into()),
                    ..TerminalMetadata::default()
                },
                boundary: None,
            },
            notice: None,
        },
    );
    let catalog = fixture.catalog();
    assert_eq!(catalog.session_title(LOCAL, FIRST), Some("live"));
    assert_eq!(catalog.session_title(REMOTE, VPS), Some("Release"));
    open(
        &mut window,
        &fixture,
        LOCAL,
        FIRST,
        catalog.content(&fixture.procs[0]),
    );

    for (preset, work, access) in [
        (RunMode::Plan, WorkMode::Plan, AccessMode::ReadOnly),
        (RunMode::Ask, WorkMode::Execute, AccessMode::Ask),
        (RunMode::Auto, WorkMode::Execute, AccessMode::Auto),
        (RunMode::Full, WorkMode::Execute, AccessMode::Full),
    ] {
        assert_eq!(preset.modes(), (work, access));
        assert_eq!(RunMode::from_modes(work, access), Some(preset));
    }
    assert_eq!(WorkspacePrefs::default().mode, RunMode::Auto);
    assert_eq!(
        window
            .dispatch(catalog, &mut prefs, Action::ModeCycle)
            .unwrap(),
        Some(HostEffect::ApplyMode {
            host: LOCAL,
            instance,
            preset: RunMode::Auto
        })
    );
    assert_eq!(fixture.procs[0].access_mode, AccessMode::Ask);
    assert_eq!(
        window
            .dispatch(catalog, &mut prefs, Action::ModeSelect(RunMode::Plan))
            .unwrap(),
        Some(HostEffect::ApplyMode {
            host: LOCAL,
            instance,
            preset: RunMode::Plan
        })
    );
    let preference = prefs.get_mut(&WORKSPACES[0].id).unwrap();
    preference.model_id = Some("model-a".into());
    preference.pane_kind = NewPaneKind::Terminal;
    let expected = preference.clone();
    assert_eq!(
        window
            .dispatch(catalog, &mut prefs, Action::NewTab)
            .unwrap(),
        Some(HostEffect::OpenTab {
            host: LOCAL,
            session: FIRST,
            cwd: Some("/work/live".into()),
            prefs: expected
        })
    );
    assert_eq!(window.layouts().len(), 1);
    for (host, session, mode) in [(REMOTE, VPS, RunMode::Auto), (LOCAL, FIRST, RunMode::Plan)] {
        window
            .dispatch(catalog, &mut prefs, Action::SelectSession { host, session })
            .unwrap();
        let Some(HostEffect::OpenTab { prefs: actual, .. }) = window
            .dispatch(catalog, &mut prefs, Action::NewTab)
            .unwrap()
        else {
            panic!("expected a request to open a tab");
        };
        assert_eq!(actual.mode, mode);
    }
}

#[test]
fn scroll_follows_only_at_bottom_and_select_all_respects_alt_screen() {
    let mut fixture = Fixture::new();
    fixture.add(LOCAL, FIRST, 1, ProcState::Running);
    let mut window = WindowState::default();
    let pane = open(
        &mut window,
        &fixture,
        LOCAL,
        FIRST,
        fixture.catalog().content(&fixture.procs[0]),
    );
    assert!(window.entries_arrived(pane).unwrap());
    assert!(!window.focused_pane().unwrap().scroll.unread_below);
    window.scroll_changed(pane, false).unwrap();
    assert!(!window.entries_arrived(pane).unwrap());
    assert!(window.focused_pane().unwrap().scroll.unread_below);
    window.jump_to_bottom(pane).unwrap();
    assert_eq!(
        window.focused_pane().unwrap().scroll,
        PaneScrollState::default()
    );
    for (alt_screen, extent) in [
        (false, SelectionExtent::ScreenAndScrollback),
        (true, SelectionExtent::Screen),
    ] {
        assert_eq!(
            run(&mut window, &fixture, Action::SmartSelectAll { alt_screen }),
            Some(HostEffect::SelectAll { pane, extent })
        );
    }
}

#[test]
fn command_metadata_and_shortcuts_resolve_to_the_same_typed_actions() {
    let mut ids = BTreeSet::new();
    let mut shortcuts = BTreeSet::new();
    for meta in ACTIONS {
        assert!(ids.insert(meta.id));
        for shortcut in meta
            .shortcut
            .into_iter()
            .chain(meta.shortcut_aliases.iter().copied())
        {
            assert!(shortcuts.insert((shortcut.mode, shortcut.sequence)));
            assert_eq!(
                action_for_shortcut(shortcut.mode, shortcut.sequence),
                Some(meta)
            );
        }
        assert_eq!(search_actions(meta.id).first(), Some(&meta));
        if let Ok(action) = meta.id.parse::<Action>() {
            assert_eq!(action.meta(), meta);
        }
    }
    assert_eq!(search_actions("pn splt rght")[0].id, "pane.split_right");
    assert_eq!("chrome.focus".parse(), Ok(Action::FocusToggle));
    assert_eq!(
        "chrome.follow".parse(),
        Ok(Action::FocusFollow { enabled: true })
    );
    assert_eq!(
        "proc.mode_select".parse::<Action>(),
        Err(ActionError::MissingArgument)
    );
    assert_eq!(
        action_for_shortcut(Some("terminal"), &["⌘A"]).unwrap().id,
        "selection.smart_all"
    );
    assert!(action_for_shortcut(None, &["⌘A", "Esc"]).is_none());
}

#[test]
fn invalid_layout_is_atomic_and_unresolved_blocks_go_through_host() {
    let fixture = Fixture::new();
    let mut window = WindowState::default();
    let foreign = LayoutSpec::Horizontal {
        ratio: SplitRatio::HALF,
        first: Box::new(LayoutSpec::Leaf(content(FIRST, "Valid first leaf"))),
        second: Box::new(LayoutSpec::Leaf(content(VPS, "Foreign leaf"))),
    };
    assert_eq!(
        window.open_layout(fixture.catalog(), LOCAL, FIRST, None, foreign),
        Err(ActionError::WrongSession)
    );
    assert!(window.layouts().is_empty());
    assert_eq!(
        open(
            &mut window,
            &fixture,
            LOCAL,
            FIRST,
            content(FIRST, "Report")
        ),
        PaneId(1)
    );
    let peek = content(FIRST, "Unresolved");
    assert_eq!(
        run(
            &mut window,
            &fixture,
            Action::OpenPeek {
                target: PeekTarget::Block(peek.block)
            }
        ),
        Some(HostEffect::ResolvePeek {
            host: LOCAL,
            block: peek.block
        })
    );
    assert!(window.peek().is_none());
    window
        .show_peek(
            fixture.catalog(),
            Peek {
                host: LOCAL,
                content: peek,
            },
        )
        .unwrap();
    assert!(window.peek().is_some());
}

#[test]
fn undo_close_keeps_edits_made_after_the_close() {
    let fixture = Fixture::new();
    let mut window = WindowState::default();
    let a = open(&mut window, &fixture, LOCAL, FIRST, content(FIRST, "A"));
    run(
        &mut window,
        &fixture,
        Action::SplitRight {
            content: content(FIRST, "B"),
        },
    );
    let b = window.focused_pane().unwrap().id;
    run(&mut window, &fixture, Action::ClosePane);
    run(
        &mut window,
        &fixture,
        Action::SplitDown {
            content: content(FIRST, "C"),
        },
    );
    let c = window.focused_pane().unwrap().id;
    run(&mut window, &fixture, Action::UndoClose);
    assert_eq!(
        window
            .active_layout()
            .unwrap()
            .tree
            .panes()
            .iter()
            .map(|pane| pane.id)
            .collect::<Vec<_>>(),
        [a, b, c]
    );
}

#[test]
fn terminal_activity_authority_and_notification_details_are_independent() {
    let mut fixture = Fixture::new();
    let instance = fixture.add(LOCAL, FIRST, 7, ProcState::Running);
    let mut terminal = TerminalPresentation {
        activity: TerminalActivity {
            target: instance,
            session: FIRST,
            metadata: TerminalMetadata {
                status: Some(TerminalProgramStatus {
                    state: TerminalProgramState::Working,
                    summary: "Running the parser".into(),
                }),
                progress: Some(TerminalProgress {
                    state: TerminalProgressState::Error,
                    percent: Some(61),
                }),
                ..TerminalMetadata::default()
            },
            boundary: Some(TerminalShellBoundary::CommandFinished { exit_code: Some(0) }),
        },
        notice: Some("Background \n checkpoint".into()),
    };
    let mut window = WindowState::default();
    let mut check = |terminal: &TerminalPresentation, expected, note: &str| {
        fixture.terminal.insert(instance, terminal.clone());
        let catalog = fixture.catalog();
        assert_eq!(catalog.status(&fixture.procs[0]), expected);
        let sidebar = window.navigation(catalog, &RadarFilter::default());
        assert_eq!(items(&sidebar)[0].summary, note);
        run(&mut window, &fixture, Action::RadarToggle);
        let radar = window.navigation(catalog, &RadarFilter::default());
        if expected != RadarStatus::Idle {
            assert_eq!(
                items(&radar)[0].summary,
                format!("{note} · Background checkpoint"),
            );
        }
        window.close_overlay();
    };
    check(&terminal, RadarStatus::Working, "Running the parser");
    terminal.activity.metadata.status = None;
    check(
        &terminal,
        RadarStatus::Error,
        "Terminal progress failed · 61%",
    );
    for (state, expected, note) in [
        (
            TerminalProgressState::Normal,
            RadarStatus::Working,
            "Terminal progress · 61%",
        ),
        (
            TerminalProgressState::Indeterminate,
            RadarStatus::Working,
            "Terminal progress",
        ),
        (
            TerminalProgressState::Paused,
            RadarStatus::Blocked,
            "Terminal progress paused · 61%",
        ),
        (
            TerminalProgressState::Clear,
            RadarStatus::Done,
            "Command completed",
        ),
    ] {
        terminal.activity.metadata.progress = Some(TerminalProgress {
            state,
            percent: Some(61),
        });
        check(&terminal, expected, note);
    }
    terminal.activity.boundary = Some(TerminalShellBoundary::CommandFinished {
        exit_code: Some(42),
    });
    check(
        &terminal,
        RadarStatus::Error,
        "Command exited with status 42",
    );
    terminal.activity.boundary = Some(TerminalShellBoundary::PromptStart);
    check(&terminal, RadarStatus::Idle, "Shell prompt");
    terminal.activity.boundary = Some(TerminalShellBoundary::CommandStart);
    check(&terminal, RadarStatus::Idle, "Shell prompt");
    terminal.activity.boundary = Some(TerminalShellBoundary::CommandExecuted);
    check(&terminal, RadarStatus::Working, "Command running");
    terminal.activity.boundary = None;
    check(&terminal, RadarStatus::Working, "Working");
    assert_eq!(fixture.procs[0].state, ProcState::Running);

    fixture.procs[0].state = blocked("Waiting for approval");
    fixture
        .terminal
        .get_mut(&instance)
        .unwrap()
        .activity
        .metadata
        .status = Some(TerminalProgramStatus {
        state: TerminalProgramState::Working,
        summary: "Still running".into(),
    });
    let catalog = fixture.catalog();
    let row = window.navigation(catalog, &RadarFilter::default());
    assert_eq!(items(&row)[0].status, RadarStatus::Blocked);
    assert_eq!(items(&row)[0].summary, "Waiting for approval");
}
