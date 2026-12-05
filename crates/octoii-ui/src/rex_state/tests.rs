use std::collections::BTreeSet;

use octoii_core::proc_kernel::{
    AccessMode, BlockReason, DriverKind, ProcKind, ProcRecord, ProcState,
};

use super::*;

const MAIN: WindowId = WindowId(1);
const SECOND: WindowId = WindowId(2);
const LOCAL: HostId = HostId([1; 32]);
const REMOTE: HostId = HostId([2; 32]);
const EMPTY: HostId = HostId([3; 32]);
const FIRST: SessionKey = SessionKey {
    host: LOCAL,
    session: SessionId([1; 16]),
};
const OTHER: SessionKey = SessionKey {
    host: LOCAL,
    session: SessionId([2; 16]),
};
const VPS: SessionKey = SessionKey {
    host: REMOTE,
    session: SessionId([3; 16]),
};
const IDLE: SessionKey = SessionKey {
    host: EMPTY,
    session: SessionId([4; 16]),
};

fn session(key: SessionKey, workspace: u8, title: &str) -> SessionRecord {
    SessionRecord {
        id: key.session,
        workspace: WorkspaceId([workspace; 16]),
        title: title.into(),
        created_ms: 0,
    }
}

fn fixture() -> WorkbenchModel {
    let mut model = WorkbenchModel::default();
    for (host, name) in [(LOCAL, "laptop"), (REMOTE, "vps"), (EMPTY, "idle host")] {
        model.register_host(host, name);
    }
    for (host, workspace, title, root) in [
        (LOCAL, 1, "octoii", "/work/octoii"),
        (LOCAL, 2, "scratch", "/work/scratch"),
        (REMOTE, 3, "release", "/srv/release"),
        (EMPTY, 4, "archive", "/archive"),
    ] {
        model
            .register_workspace(host, WorkspaceId([workspace; 16]), title, root)
            .unwrap();
    }
    for (key, workspace, title) in [
        (FIRST, 1, "Untitled session"),
        (OTHER, 2, "Scratch"),
        (VPS, 3, "Release"),
        (IDLE, 4, "Idle"),
    ] {
        model
            .register_session(key.host, &session(key, workspace, title))
            .unwrap();
    }
    model.add_window(MAIN);
    model.add_window(SECOND);
    model
}

fn proc(key: SessionKey, id: u8, state: ProcState) -> ProcRecord {
    ProcRecord {
        id: ProcId([id; 16]),
        instance_gen: 1,
        display_ref: format!("p{id}"),
        alias: None,
        session_id: key.session,
        kind: ProcKind::Agent,
        spawned_by: Some(ProcId([255; 16])),
        host: key.host,
        driver: DriverKind::default(),
        account_source: Default::default(),
        access_mode: AccessMode::ReadOnly,
        work_mode: Default::default(),
        state,
        cwd_hint: String::new(),
        created_ms: u64::from(id),
        exited_ms: None,
    }
}

fn blocked(summary: &str) -> ProcState {
    ProcState::Blocked {
        reason: BlockReason::Terminal,
        summary: summary.into(),
    }
}

fn observe(model: &mut WorkbenchModel, key: SessionKey, id: u8, state: ProcState) -> ProcTarget {
    let record = proc(key, id, state);
    assert_eq!(
        model.observe_proc(&record, Observation::Snapshot(1)),
        Ok(None)
    );
    ProcTarget {
        session: key,
        instance: record.instance(),
    }
}

fn content(key: SessionKey, title: &str) -> PaneContent {
    let kind = BlockKind::Artifact(title.into());
    PaneContent {
        block: BlockRef::for_kind(key.session, &kind),
        kind,
        title: title.into(),
        instance: None,
        cwd: None,
    }
}

fn run(model: &mut WorkbenchModel, command: UiCommand) -> CommandEffect {
    model.dispatch(MAIN, command).unwrap()
}

fn pane(effect: CommandEffect) -> PaneTarget {
    let CommandEffect::FocusPane {
        host,
        session,
        tab,
        pane,
    } = effect
    else {
        panic!("expected pane focus, got {effect:?}");
    };
    PaneTarget {
        tab: TabTarget {
            session: SessionKey { host, session },
            tab,
        },
        pane,
    }
}

fn open(model: &mut WorkbenchModel, key: SessionKey, title: &str) -> PaneTarget {
    pane(
        model
            .open_tab(MAIN, key, None, content(key, title))
            .unwrap(),
    )
}

fn split(model: &mut WorkbenchModel, key: SessionKey, title: &str, axis: SplitAxis) -> PaneTarget {
    pane(run(
        model,
        UiCommand::PaneSplit {
            axis,
            content: content(key, title),
        },
    ))
}

fn active_tree(model: &WorkbenchModel) -> &SplitTree {
    &model.window(MAIN).unwrap().active().unwrap().tree
}

fn rows(navigation: &Navigation) -> Vec<&NavigationItem> {
    navigation
        .hosts
        .iter()
        .flat_map(|host| &host.workspaces)
        .flat_map(|workspace| &workspace.sessions)
        .flat_map(|session| {
            session
                .tabs
                .iter()
                .flat_map(|tab| &tab.items)
                .chain(&session.background)
        })
        .collect()
}

#[test]
fn radar_keeps_the_catalog_hierarchy_and_counts_each_proc_once() {
    let mut model = fixture();
    let review = observe(&mut model, FIRST, 1, blocked("Needs\n\t review"));
    observe(&mut model, OTHER, 2, ProcState::Idle);
    observe(
        &mut model,
        VPS,
        3,
        ProcState::Failed {
            reason: "Deploy failed".into(),
        },
    );
    observe(&mut model, VPS, 4, ProcState::Running);
    observe(&mut model, VPS, 5, ProcState::Exited { code: Some(0) });
    observe(&mut model, IDLE, 6, ProcState::Idle);
    let mounted = model.process(review).unwrap().content();
    let first = pane(
        model
            .open_tab(MAIN, FIRST, Some("Initial".into()), mounted.clone())
            .unwrap(),
    );
    let preferred = pane(
        model
            .open_tab(MAIN, FIRST, Some("Current".into()), mounted)
            .unwrap(),
    );

    let normal = model.navigation(MAIN).unwrap();
    assert_eq!(normal.hosts.len(), 3);
    assert_eq!(normal.hosts[0].workspaces.len(), 2);
    assert_eq!(rows(&normal).len(), 7); // Six Procs, one deliberately opened in two tabs.
    assert_eq!(
        normal.counts,
        RadarCounts {
            blocked: 1,
            error: 1,
            working: 1,
            done: 1,
            idle: 2
        }
    );

    run(&mut model, UiCommand::RadarToggle);
    let radar = model.navigation(MAIN).unwrap();
    assert_eq!(
        radar.hosts.iter().map(|host| host.id).collect::<Vec<_>>(),
        [LOCAL, REMOTE]
    );
    assert_eq!(radar.hosts[0].workspaces[0].id, WorkspaceId([1; 16]));
    assert_eq!(radar.hosts[1].workspaces[0].id, WorkspaceId([3; 16]));
    let items = rows(&radar);
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].target, ActivateTarget::Pane(preferred));
    assert_eq!(items[0].summary, "Needs review");
    assert!(
        !items
            .iter()
            .any(|item| item.target == ActivateTarget::Pane(first))
    );

    model
        .set_radar_filter(
            MAIN,
            RadarFilter {
                statuses: BTreeSet::from([RadarStatus::Blocked, RadarStatus::Error]),
                query: String::new(),
            },
        )
        .unwrap();
    let filter = model.navigation(MAIN).unwrap();
    assert_eq!(
        rows(&filter)
            .iter()
            .map(|row| row.status)
            .collect::<Vec<_>>(),
        [RadarStatus::Blocked, RadarStatus::Error]
    );
    model
        .set_radar_filter(
            MAIN,
            RadarFilter {
                statuses: BTreeSet::from([RadarStatus::Blocked]),
                query: "OCTOII review".into(),
            },
        )
        .unwrap();
    assert_eq!(rows(&model.navigation(MAIN).unwrap()).len(), 1);
    model
        .set_radar_filter(
            MAIN,
            RadarFilter {
                statuses: BTreeSet::from([RadarStatus::Error]),
                query: "OCTOII review".into(),
            },
        )
        .unwrap();
    let empty = model.navigation(MAIN).unwrap();
    assert!(empty.hosts.is_empty());
    assert_eq!(empty.counts, normal.counts);
    let overview = model.tabs_overview(MAIN, "initial").unwrap();
    assert_eq!(rows(&overview)[0].target, ActivateTarget::Pane(first));
    assert_eq!(model.navigation(SECOND).unwrap().hosts.len(), 3);
}

#[test]
fn radar_edges_are_ordered_exact_background_transitions() {
    let mut model = fixture();
    let mut record = proc(FIRST, 7, ProcState::Running);
    assert_eq!(
        model.observe_proc(&record, Observation::Snapshot(10)),
        Ok(None)
    );
    let target = ProcTarget {
        session: FIRST,
        instance: record.instance(),
    };
    let terminal = |sequence, status, summary: &str| TerminalObservation {
        order: Observation::Live(sequence),
        status: Some(status),
        summary: summary.into(),
        cwd: None,
    };
    let edge = model
        .observe_terminal(target, terminal(1, OscStatus::Blocked, "approval\nrequest"))
        .unwrap();
    assert_eq!(
        (edge.before, edge.after, edge.summary.as_str()),
        (
            Some(RadarStatus::Working),
            RadarStatus::Blocked,
            "approval request"
        )
    );
    assert_eq!(
        model.observe_terminal(target, terminal(2, OscStatus::Blocked, "changed note")),
        None
    );
    assert_eq!(
        model.observe_terminal(target, terminal(1, OscStatus::Done, "")),
        None
    );
    let pane = model.process(target).unwrap().content();
    model.open_tab(MAIN, FIRST, None, pane).unwrap();
    model.set_foreground(Some(MAIN)).unwrap();
    assert_eq!(
        model.observe_terminal(target, terminal(3, OscStatus::Done, "")),
        None
    );
    assert_eq!(model.radar_counts().done, 1);

    model.set_foreground(Some(SECOND)).unwrap();
    assert_eq!(
        model
            .observe_terminal(target, terminal(4, OscStatus::Clear, ""))
            .unwrap()
            .after,
        RadarStatus::Working
    );
    record.state = blocked("Host approval");
    assert_eq!(
        model
            .observe_proc(&record, Observation::Live(11))
            .unwrap()
            .unwrap()
            .after,
        RadarStatus::Blocked
    );
    assert_eq!(
        model.observe_terminal(target, terminal(5, OscStatus::Error, "")),
        None
    );
    record.state = ProcState::Exited { code: Some(0) };
    assert_eq!(
        model
            .observe_proc(&record, Observation::Live(12))
            .unwrap()
            .unwrap()
            .after,
        RadarStatus::Done
    );
    assert_eq!(
        model.observe_terminal(target, terminal(6, OscStatus::Blocked, "")),
        None
    );

    record.instance_gen += 1;
    record.state = ProcState::Running;
    assert_eq!(
        model.observe_proc(&record, Observation::Snapshot(1)),
        Ok(None)
    );
    assert_eq!(
        model.observe_terminal(target, terminal(7, OscStatus::Blocked, "")),
        None
    );
    let mut stale = record.clone();
    stale.instance_gen -= 1;
    stale.state = blocked("stale generation");
    assert_eq!(model.observe_proc(&stale, Observation::Live(999)), Ok(None));
    record.state = ProcState::Failed {
        reason: "failed".into(),
    };
    assert_eq!(model.observe_proc(&record, Observation::Live(1)), Ok(None));
    assert_eq!(model.radar_counts().working, 1);
    assert!("changed screen text".parse::<OscStatus>().is_err());
}

#[test]
fn navigation_buttons_toggle_the_correct_surface_and_stage_preserves_layout() {
    let mut model = fixture();
    let nav = |model: &WorkbenchModel| model.window(MAIN).unwrap().nav();
    assert!(nav(&model).show_top_tabs());
    assert_eq!(nav(&model).left_button(), Some(CommandId::TabsOverview));
    assert_eq!(
        run(&mut model, UiCommand::TabsOverview),
        CommandEffect::ShowOverlay(Overlay::TabsOverview)
    );
    run(&mut model, UiCommand::ToolbarToggleLayout);
    assert_eq!(model.window(MAIN).unwrap().overlay(), None);
    assert!(nav(&model).show_sidebar());
    assert_eq!(nav(&model).left_button(), Some(CommandId::SidebarToggle));
    let left = nav(&model)
        .left_button()
        .unwrap()
        .spec()
        .id
        .parse()
        .unwrap();
    run(&mut model, left);
    assert!(nav(&model).sidebar_collapsed);
    assert!(!nav(&model).show_sidebar());
    run(&mut model, UiCommand::RadarToggle);
    assert_eq!(nav(&model).radar_surface(), RadarSurface::Sidebar);
    assert!(nav(&model).show_sidebar());

    run(&mut model, UiCommand::StageToggle);
    run(&mut model, UiCommand::StageFollow { enabled: true });
    assert_eq!(nav(&model).left_button(), None);
    assert!(!nav(&model).show_top_tabs());
    assert!(!nav(&model).show_sidebar());
    assert_eq!(nav(&model).radar_surface(), RadarSurface::Hidden);
    run(&mut model, UiCommand::StageToggle);
    assert!(nav(&model).show_sidebar());
    assert!(nav(&model).stage_follow);
    run(&mut model, UiCommand::ToolbarToggleLayout);
    assert!(nav(&model).show_top_tabs());
    assert_eq!(nav(&model).radar_surface(), RadarSurface::Overlay);
    assert_eq!(model.window(SECOND).unwrap().nav(), NavLayout::default());
}

#[test]
fn split_resize_balance_swap_close_and_undo_preserve_pane_identity() {
    let mut model = fixture();
    let a = open(&mut model, FIRST, "A");
    let b = split(&mut model, FIRST, "B", SplitAxis::Horizontal);
    let c = split(&mut model, FIRST, "C", SplitAxis::Vertical);
    assert_eq!(
        active_tree(&model)
            .panes()
            .iter()
            .map(|pane| pane.id)
            .collect::<Vec<_>>(),
        [a.pane, b.pane, c.pane]
    );
    assert!(model.window(MAIN).unwrap().pane_dimmed(a.pane));
    let ratio = SplitRatio::new(6_000).unwrap();
    assert_eq!(SplitRatio::new(0), None);
    run(
        &mut model,
        UiCommand::PaneResize {
            anchor: c.pane,
            ratio,
        },
    );
    let SplitTree::Split {
        axis: SplitAxis::Horizontal,
        second,
        ..
    } = active_tree(&model)
    else {
        panic!("expected a horizontal split")
    };
    assert!(
        matches!(second.as_ref(), SplitTree::Split { axis: SplitAxis::Vertical, ratio: adjusted, .. } if *adjusted == ratio)
    );

    run(&mut model, UiCommand::PaneBalance);
    run(
        &mut model,
        UiCommand::PaneSwap {
            first: b.pane,
            second: a.pane,
        },
    );
    assert_eq!(active_tree(&model).first_pane(), b.pane);
    run(&mut model, UiCommand::Activate(ActivateTarget::Pane(b)));
    run(&mut model, UiCommand::PaneZoom);
    assert_eq!(model.window(MAIN).unwrap().zoomed_pane(), Some(b.pane));
    let before = active_tree(&model).clone();
    assert_eq!(
        run(&mut model, UiCommand::PaneClose),
        CommandEffect::PaneClosed(b.pane)
    );
    assert_eq!(model.window(MAIN).unwrap().zoomed_pane(), None);
    assert!(active_tree(&model).pane(b.pane).is_none());
    assert_eq!(pane(run(&mut model, UiCommand::PaneUndoClose)), b);
    assert_eq!(active_tree(&model), &before);
    assert_eq!(pane(run(&mut model, UiCommand::PaneFocusNext)), a);
    assert_eq!(pane(run(&mut model, UiCommand::PaneFocusPrev)), b);
}

#[test]
fn close_history_is_bounded_and_windows_keep_independent_focus_and_peek() {
    let mut model = fixture();
    let secondary = pane(
        model
            .open_tab(SECOND, FIRST, None, content(FIRST, "second window"))
            .unwrap(),
    );
    model.dispatch(SECOND, UiCommand::PaneZoom).unwrap();
    model
        .show_peek(
            SECOND,
            Peek {
                session: FIRST,
                content: content(FIRST, "preview"),
            },
        )
        .unwrap();

    let mut closed = Vec::new();
    for index in 0..=CLOSED_HISTORY_LIMIT {
        let opened = open(&mut model, FIRST, &format!("Tab {index}"));
        closed.push(opened);
        run(&mut model, UiCommand::PaneClose);
    }
    assert_eq!(
        model.window(MAIN).unwrap().closed_count(),
        CLOSED_HISTORY_LIMIT
    );
    for &expected in closed[1..].iter().rev() {
        assert_eq!(pane(run(&mut model, UiCommand::PaneUndoClose)), expected);
    }
    assert_eq!(
        run(&mut model, UiCommand::PaneUndoClose),
        CommandEffect::None
    );
    assert!(
        !model
            .window(MAIN)
            .unwrap()
            .tabs(FIRST)
            .iter()
            .any(|tab| tab.id == closed[0].tab.tab)
    );
    let window = model.window(SECOND).unwrap();
    assert_eq!(window.focused_pane(), Some(secondary.pane));
    assert_eq!(window.zoomed_pane(), Some(secondary.pane));
    assert_eq!(window.peek().unwrap().content.title, "preview");
}

#[test]
fn undo_after_an_intervening_split_preserves_new_layout() {
    let mut model = fixture();
    let a = open(&mut model, FIRST, "A");
    let b = split(&mut model, FIRST, "B", SplitAxis::Horizontal);
    run(&mut model, UiCommand::PaneClose);
    let c = split(&mut model, FIRST, "C", SplitAxis::Vertical);
    assert_eq!(pane(run(&mut model, UiCommand::PaneUndoClose)), b);
    assert_eq!(
        active_tree(&model)
            .panes()
            .iter()
            .map(|pane| pane.id)
            .collect::<Vec<_>>(),
        [a.pane, b.pane, c.pane]
    );
}

#[test]
fn activation_clears_other_zoom_or_opens_the_exact_worker_in_peek() {
    let mut model = fixture();
    let local = open(&mut model, FIRST, "Local");
    let remote = open(&mut model, VPS, "Remote");
    let p7 = observe(&mut model, VPS, 7, blocked("Review"));
    let block = model.process(p7).unwrap().block;
    run(&mut model, UiCommand::Activate(ActivateTarget::Pane(local)));
    run(&mut model, UiCommand::PaneZoom);
    assert_eq!(
        run(&mut model, UiCommand::Activate(ActivateTarget::Proc(p7))),
        CommandEffect::OpenPeek(block)
    );
    let window = model.window(MAIN).unwrap();
    assert_eq!(window.focused_pane(), Some(local.pane));
    assert_eq!(window.zoomed_pane(), Some(local.pane));
    assert_eq!(window.tabs(VPS)[0].tree.panes().len(), 1);
    let promoted = pane(run(&mut model, UiCommand::PeekPromoteSplit));
    assert_eq!(promoted.tab, remote.tab);
    assert_eq!(model.window(MAIN).unwrap().zoomed_pane(), None);
    assert!(model.window(MAIN).unwrap().peek().is_none());

    run(&mut model, UiCommand::Activate(ActivateTarget::Pane(local)));
    run(&mut model, UiCommand::PaneZoom);
    assert_eq!(
        pane(run(
            &mut model,
            UiCommand::Activate(ActivateTarget::Proc(p7))
        )),
        promoted
    );
    assert_eq!(model.window(MAIN).unwrap().selected_session(), Some(VPS));
    assert_eq!(model.window(MAIN).unwrap().zoomed_pane(), None);

    for address in ["p7".to_owned(), "vps/p7".to_owned(), block.to_string()] {
        assert_eq!(
            run(&mut model, UiCommand::PeekOpen(address.parse().unwrap())),
            CommandEffect::OpenPeek(block)
        );
        assert_eq!(
            run(&mut model, UiCommand::PeekClose),
            CommandEffect::ClosePeek
        );
    }
    run(&mut model, UiCommand::PeekOpen("vps/p7".parse().unwrap()));
    let pinned = pane(run(&mut model, UiCommand::PeekPromoteTab));
    assert_ne!(pinned.tab, promoted.tab);
    assert_eq!(
        run(
            &mut model,
            UiCommand::SelectionSmartAll { alt_screen: false }
        ),
        CommandEffect::SelectAll {
            pane: pinned.pane,
            extent: SelectionExtent::ScreenAndScrollback
        }
    );
    assert_eq!(
        run(
            &mut model,
            UiCommand::SelectionSmartAll { alt_screen: true }
        ),
        CommandEffect::SelectAll {
            pane: pinned.pane,
            extent: SelectionExtent::Screen
        }
    );
    run(&mut model, UiCommand::Activate(ActivateTarget::Pane(local)));
    assert_eq!(
        run(
            &mut model,
            UiCommand::SelectionSmartAll { alt_screen: true }
        ),
        CommandEffect::SelectAll {
            pane: local.pane,
            extent: SelectionExtent::Default
        }
    );
}

#[test]
fn invalid_and_ambiguous_targets_leave_existing_focus_untouched() {
    let mut model = fixture();
    let focused = open(&mut model, FIRST, "Local");
    let record = proc(VPS, 7, ProcState::Running);
    model
        .observe_proc(&record, Observation::Snapshot(1))
        .unwrap();
    let another = SessionKey {
        host: REMOTE,
        session: SessionId([9; 16]),
    };
    model
        .register_session(REMOTE, &session(another, 3, "Second"))
        .unwrap();
    let mut other = proc(another, 8, ProcState::Running);
    other.alias = Some("p7".into());
    model
        .observe_proc(&other, Observation::Snapshot(1))
        .unwrap();
    assert_eq!(
        model.dispatch(MAIN, UiCommand::PeekOpen("vps/p7".parse().unwrap())),
        Err(CommandError::AmbiguousTarget)
    );
    assert_eq!(
        model.open_tab(MAIN, FIRST, None, content(VPS, "foreign")),
        Err(CommandError::WrongSession)
    );
    assert_eq!(
        model.dispatch(SECOND, UiCommand::Activate(ActivateTarget::Pane(focused))),
        Err(CommandError::UnknownTarget)
    );
    assert_eq!(
        model.window(MAIN).unwrap().focused_pane(),
        Some(focused.pane)
    );
    assert!(model.window(MAIN).unwrap().peek().is_none());
}

#[test]
fn directory_updates_follow_the_first_live_proc_and_seed_new_panes() {
    let mut model = fixture();
    assert_eq!(model.session_title(FIRST).as_deref(), Some("octoii"));
    let later = observe(&mut model, FIRST, 2, ProcState::Running);
    let mut first = proc(FIRST, 1, ProcState::Running);
    first.cwd_hint = "/work/automatic/".into();
    model.observe_proc(&first, Observation::Live(1)).unwrap();
    let target = ProcTarget {
        session: FIRST,
        instance: first.instance(),
    };
    model.observe_terminal(
        later,
        TerminalObservation {
            order: Observation::Snapshot(1),
            status: None,
            summary: String::new(),
            cwd: Some("/work/second".into()),
        },
    );
    assert_eq!(model.session_title(FIRST).as_deref(), Some("automatic"));
    assert_eq!(model.session_title(VPS).as_deref(), Some("Release"));
    let represented = model.process(target).unwrap().content();
    model.open_tab(MAIN, FIRST, None, represented).unwrap();
    model.observe_terminal(
        target,
        TerminalObservation {
            order: Observation::Live(2),
            status: None,
            summary: String::new(),
            cwd: Some("/work/current".into()),
        },
    );
    assert_eq!(model.session_title(FIRST).as_deref(), Some("current"));
    let inherited = split(&mut model, FIRST, "Inherited split", SplitAxis::Horizontal);
    assert_eq!(
        active_tree(&model)
            .pane(inherited.pane)
            .unwrap()
            .content
            .cwd
            .as_deref(),
        Some("/work/current")
    );
    let inherited_tab = open(&mut model, FIRST, "Inherited tab");
    assert_eq!(
        active_tree(&model)
            .pane(inherited_tab.pane)
            .unwrap()
            .content
            .cwd
            .as_deref(),
        Some("/work/current")
    );
    first.state = ProcState::Exited { code: Some(0) };
    model.observe_proc(&first, Observation::Live(2)).unwrap();
    assert_eq!(model.session_title(FIRST).as_deref(), Some("second"));
    let foreign = open(&mut model, VPS, "Remote default");
    assert_eq!(
        active_tree(&model)
            .pane(foreign.pane)
            .unwrap()
            .content
            .cwd
            .as_deref(),
        Some("/srv/release")
    );
}

#[test]
fn command_ids_shortcuts_fuzzy_lookup_and_dispatch_share_the_registry() {
    let ids: BTreeSet<_> = COMMANDS.iter().map(|spec| spec.id).collect();
    assert_eq!(ids.len(), COMMANDS.len());
    let shortcuts = COMMANDS
        .iter()
        .filter_map(|spec| spec.shortcut)
        .collect::<Vec<_>>();
    assert_eq!(
        shortcuts.iter().copied().collect::<BTreeSet<_>>().len(),
        shortcuts.len()
    );
    for spec in COMMANDS {
        assert_eq!(spec.id.parse(), Ok(spec.command));
        assert_eq!(spec.command.spec(), spec);
        assert_eq!(search_commands(spec.id).first(), Some(&spec));
        if let Some(shortcut) = spec.shortcut {
            assert_eq!(CommandId::from_shortcut(shortcut), Some(spec.command));
        }
        if let Ok(command) = spec.id.parse::<UiCommand>() {
            assert_eq!(command.id(), Some(spec.command));
        }
    }
    assert!("pane.unknown".parse::<CommandId>().is_err());
    assert_eq!(
        search_commands("pn splt rght")[0].command,
        CommandId::PaneSplitRight
    );
    assert_eq!(search_commands("scrollback")[0].shortcut, Some("⌘A"));
    assert!(search_commands("zzz no matches").is_empty());
    assert_eq!(
        "peek.open".parse::<UiCommand>(),
        Err(CommandError::MissingArgument)
    );
    let mut model = fixture();
    run(&mut model, "stage.toggle".parse().unwrap());
    run(&mut model, "stage.follow".parse().unwrap());
    assert!(model.window(MAIN).unwrap().nav().stage_mode);
    assert!(model.window(MAIN).unwrap().nav().stage_follow);
    assert_eq!(
        UiCommand::StageFollow { enabled: true }.id(),
        Some(CommandId::StageFollow)
    );
    assert_eq!(
        run(&mut model, UiCommand::PaletteOpen),
        CommandEffect::ShowOverlay(Overlay::Palette)
    );
    assert_eq!(
        run(&mut model, UiCommand::SessionSwitch),
        CommandEffect::ShowOverlay(Overlay::SessionSwitch)
    );
}

#[test]
fn a_peek_bound_to_an_old_instance_cannot_be_promoted_as_its_replacement() {
    let mut model = fixture();
    let original = open(&mut model, FIRST, "Current");
    let mut record = proc(FIRST, 7, ProcState::Running);
    model
        .observe_proc(&record, Observation::Snapshot(1))
        .unwrap();
    run(&mut model, UiCommand::PeekOpen("p7".parse().unwrap()));
    record.instance_gen += 1;
    model
        .observe_proc(&record, Observation::Snapshot(1))
        .unwrap();
    assert_eq!(
        model.dispatch(MAIN, UiCommand::PeekPromoteSplit),
        Err(CommandError::UnknownTarget)
    );
    assert_eq!(
        model.window(MAIN).unwrap().focused_pane(),
        Some(original.pane)
    );
    assert_eq!(active_tree(&model).panes().len(), 1);
    assert_eq!(
        model
            .window(MAIN)
            .unwrap()
            .peek()
            .unwrap()
            .content
            .instance
            .unwrap()
            .instance_gen,
        1
    );
}
