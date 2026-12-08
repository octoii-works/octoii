use super::*;
use octara::{model::input::HostReply, runtime::Input};
use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

fn artifact(id: u8, text: &str) -> MountedBlock {
    serde_json::from_value(serde_json::json!({
            "pane": {
                "block": {"session_id": octoii_core::SessionId([id; 16]), "id": octoii_core::BlockId([id+1; 16])},
                "kind": {"artifact": format!("report-{id}")},
                "recorded": null,
                "owner": {"proc_id": octoii_core::ProcId([id; 16]), "instance_gen": 8},
                "source_cursor": {"volume": vec![id;16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![id;32]},
            },
            "title": format!("Report {id}"),
            "text": text,
            "browser": null,
            "browser_evidence": null,
        })).unwrap()
}

#[test]
fn browser_handoff_controls_stay_outside_the_painted_artifact() {
    use octoii_core::{
        ArtifactLink, ArtifactPointer, BrowserEvidence, SessionRecord, browser::BrowserTarget,
    };

    let display = WindowMount::default();
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(display.clone())).unwrap()[0];
    let mut mounted = artifact(6, "Authorized artifact contents");
    let pane = mounted.pane.clone();
    let session = pane.block.session_id;
    mounted.browser_evidence = Some(Box::new(BrowserEvidence {
        artifact: ArtifactLink {
            block: pane.block,
            title: "Host browser screenshot".into(),
            content: ArtifactPointer {
                origin: HostId([9; 32]),
                digest: [8; 32],
                size: 32,
            },
        },
        target: BrowserTarget::Url("https://preview.example.test/".into()),
    }));
    update(
        &display,
        driver.app_mut(),
        window,
        WindowSnapshot {
            sessions: vec![SessionRecord {
                id: session,
                workspace: WorkspaceId([3; 16]),
                title: "Evidence".into(),
                created_ms: 0,
            }],
            ..WindowSnapshot::default()
        },
    )
    .unwrap();
    display_command(
        &display,
        driver.app_mut(),
        window,
        WindowCommand::Open {
            block: mounted,
            place: BlockPlacement::Replace,
            scope: Some(session),
            focus: false,
        },
    )
    .unwrap();
    let painted = capture_pane(&display, driver.app_mut(), window, &pane).unwrap();
    let tree = driver.app().runtime().window(window).unwrap().tree();
    let [handoff] = tree.test_ids("browser-evidence-open") else {
        panic!("missing handoff CTA")
    };
    assert!(!tree.subtree(painted).any(|node| node == *handoff));
    assert!(tree.subtree(painted).any(|node| {
        tree.text(node)
            .is_some_and(|text| &*text.text == "Authorized artifact contents")
    }));
}

fn press(driver: &mut HeadlessDriver, window: WindowId, id: &str) {
    let tree = driver.app().runtime().window(window).unwrap().tree();
    let [node] = tree.test_ids(id) else {
        panic!("expected one {id} node")
    };
    let target = tree.guard(*node);
    let result = driver.execute(AgentRequest::new(
        Some(window),
        AgentCommand::Act {
            target,
            action: AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        },
    ));
    assert!(result.ok, "{result:?}");
}

fn bounds(driver: &HeadlessDriver, window: WindowId, id: &str) -> Rect {
    let runtime = driver.app().runtime().window(window).unwrap();
    let [node] = runtime.tree().test_ids(id) else {
        panic!("expected one {id} node");
    };
    runtime.devtools_node_bounds(*node).unwrap()
}

#[test]
fn titlebar_buttons_fit_beside_the_traffic_lights() {
    use crate::design::tokens::TOOLBAR_HEIGHT;
    use octara::model::window::WindowChrome;

    let prefs = ClientAppearancePrefs::default();
    let mount = WindowMount::default().with_appearance(prefs.clone());
    let mut driver = HeadlessDriver::default();
    let window = driver
        .launch(crate::desktop_app(mount.clone(), &prefs, ColorScheme::Dark))
        .unwrap()[0];
    let lights = Rect::new(16., 14., 60., 14.);
    driver
        .dispatch(
            window,
            Input::Host(HostReply::ChromeChanged(WindowChrome {
                titlebar_height: 28.,
                traffic_light_rect: Some(lights),
                leading_inset: lights.right(),
                trailing_inset: 0.,
            })),
        )
        .unwrap();

    let toggle = bounds(&driver, window, "sidebar-toggle");
    for (width, direct, menu) in [
        (
            228,
            &["open-activity", "open-command-palette", "new-session"][..],
            &[][..],
        ),
        (
            196,
            &["toolbar-overflow", "new-session"][..],
            &["overflow-activity", "overflow-palette"][..],
        ),
        (
            160,
            &["toolbar-overflow"][..],
            &[
                "overflow-activity",
                "overflow-palette",
                "overflow-new-session",
            ][..],
        ),
    ] {
        update_appearance(
            &mount,
            driver.app_mut(),
            window,
            ClientAppearancePrefs {
                sidebar_width: width,
                ..prefs.clone()
            },
        )
        .unwrap();
        let bar = bounds(&driver, window, "window-chrome");
        assert_eq!(bar.w, f32::from(width));
        assert_eq!(bar.h, TOOLBAR_HEIGHT as f32);
        assert_eq!(bounds(&driver, window, "sidebar-toggle"), toggle);
        let mut previous_right = lights.right();
        for id in std::iter::once("sidebar-toggle").chain(direct.iter().copied()) {
            let button = bounds(&driver, window, id);
            assert_eq!(button.y + button.h / 2., lights.y + lights.h / 2.);
            assert!(button.x > previous_right);
            assert!(button.right() < bar.right());
            previous_right = button.right();
        }
        assert_eq!(bar.right() - previous_right, 6.);
        for id in ["sidebar-filter", "sidebar-daemon", "sidebar-hosts"] {
            assert!(bounds(&driver, window, id).right() < bar.right());
        }
        if !menu.is_empty() {
            press(&mut driver, window, "toolbar-overflow");
            for id in menu {
                assert!(bounds(&driver, window, id).w > 0.);
            }
            let has_new = driver
                .app()
                .runtime()
                .window(window)
                .unwrap()
                .tree()
                .test_ids("overflow-new-session")
                .len();
            assert_eq!(has_new, usize::from(width == 160));
            press(&mut driver, window, "overflow-activity");
            assert!(bounds(&driver, window, "activity-popover").w > 0.);
            let shell = mount.get(window).unwrap();
            driver
                .app_mut()
                .update_window(window, |w| shell.run(w, Action::Escape))
                .unwrap();
            press(&mut driver, window, "toolbar-overflow");
            press(&mut driver, window, "overflow-palette");
            assert!(bounds(&driver, window, "command-palette").w > 0.);
            driver
                .app_mut()
                .update_window(window, |w| shell.run(w, Action::Escape))
                .unwrap();
        }
    }
}

#[test]
fn toolbar_edges_and_focus_keep_the_same_terminal_mounted() {
    use crate::design::appearance::{PaneMaterial, PaneStyle};

    let mount = WindowMount::default().with_terminal(|_, _| text("VT").test_id("test-vt"));
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
    let mut block = artifact(1, "");
    block.pane.kind = BlockKind::Terminal(block.pane.owner.proc_id);
    block.text = None;
    display_command(
        &mount,
        driver.app_mut(),
        window,
        WindowCommand::Open {
            block,
            place: BlockPlacement::Replace,
            scope: None,
            focus: false,
        },
    )
    .unwrap();
    let node = |driver: &HeadlessDriver| {
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [terminal] = tree.test_ids("test-vt") else {
            panic!("expected one terminal");
        };
        *terminal
    };
    let terminal = node(&driver);
    for layout in [
        ToolbarLayout::Left,
        ToolbarLayout::Above,
        ToolbarLayout::Right,
        ToolbarLayout::Below,
    ] {
        update_appearance(
            &mount,
            driver.app_mut(),
            window,
            ClientAppearancePrefs {
                toolbar_layout: layout,
                pane_style: PaneStyle::Compact,
                pane_material: PaneMaterial::Glass,
                hover_tool_headers: true,
                ..ClientAppearancePrefs::default()
            },
        )
        .unwrap();
        let bar = bounds(&driver, window, "window-chrome");
        let canvas = bounds(&driver, window, "workspace-canvas");
        match layout {
            ToolbarLayout::Left => assert!(bar.right() < canvas.x),
            ToolbarLayout::Right => assert!(canvas.right() < bar.x),
            ToolbarLayout::Above => assert!(bar.bottom() <= canvas.y),
            ToolbarLayout::Below => assert!(canvas.bottom() <= bar.y),
        }
        assert_eq!(node(&driver), terminal);
        let shell = mount.get(window).unwrap();
        driver
            .app_mut()
            .update_window(window, |w| shell.run(w, Action::FocusToggle))
            .unwrap();
        assert_eq!(node(&driver), terminal);
        display_command(
            &mount,
            driver.app_mut(),
            window,
            WindowCommand::ToggleFocus {
                scope: None,
                focus: false,
            },
        )
        .unwrap();
        assert_eq!(bounds(&driver, window, "window-chrome"), bar);
        assert_eq!(node(&driver), terminal);
    }
}

#[test]
fn toolbar_routes_settings_and_workspace_picker_with_protected_intents() {
    let mount = WindowMount::default();
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
    for (id, intent) in [
        (
            "sidebar-daemon",
            Intent::OpenSettings {
                page: SettingsPage::Daemon,
            },
        ),
        (
            "sidebar-hosts",
            Intent::OpenSettings {
                page: SettingsPage::RemoteHosts,
            },
        ),
        ("sidebar-add-folder", Intent::AddWorkspace),
    ] {
        press(&mut driver, window, id);
        assert_eq!(
            take_intent(&mount, driver.app_mut(), window).unwrap(),
            Some(intent)
        );
    }
    let shell = mount.get(window).unwrap();
    driver
        .app_mut()
        .update_window(window, |w| shell.run(w, Action::ToolbarRight))
        .unwrap();
    assert_eq!(
        take_intent(&mount, driver.app_mut(), window).unwrap(),
        Some(Intent::SetToolbarLayout {
            layout: ToolbarLayout::Right
        }),
    );
}

#[test]
fn palette_keyboard_routes_settings_and_can_switch_picker_modes() {
    use octara::model::input::{InteractionEvent, KeyEvent, Modifiers};

    let mount = WindowMount::default();
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
    let shell = mount.get(window).unwrap();
    let key = |driver: &mut HeadlessDriver, key, modifiers| {
        driver
            .dispatch(
                window,
                Input::Interaction(InteractionEvent::Key(KeyEvent::new(key, modifiers))),
            )
            .unwrap();
    };
    key(&mut driver, Key::Char('k'), Modifiers::META);
    let palette = bounds(&driver, window, "command-palette");
    assert_eq!(palette.w, 480.);
    driver
        .app_mut()
        .update_window(window, |w| {
            w.set(shell.query, "picker.sessions".into());
        })
        .unwrap();
    key(&mut driver, Key::Enter, Modifiers::empty());
    bounds(&driver, window, "navigation-picker");
    key(&mut driver, Key::Escape, Modifiers::empty());

    key(
        &mut driver,
        Key::Char('p'),
        Modifiers::META | Modifiers::SHIFT,
    );
    bounds(&driver, window, "command-palette");
    key(&mut driver, Key::Enter, Modifiers::META);
    assert_eq!(
        take_intent(&mount, driver.app_mut(), window).unwrap(),
        Some(Intent::OpenSettings {
            page: SettingsPage::Shortcuts
        })
    );
    assert!(
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .test_ids("command-palette")
            .is_empty()
    );

    key(&mut driver, Key::Char(','), Modifiers::META);
    assert_eq!(
        take_intent(&mount, driver.app_mut(), window).unwrap(),
        Some(Intent::OpenSettings {
            page: SettingsPage::General
        })
    );
}

#[test]
fn split_resize_and_zoom_preserve_native_mount_and_exact_capture_scope() {
    use crate::design::appearance::PaneStyle;
    use octara::model::input::{InteractionEvent, KeyEvent, Modifiers};

    let mount = WindowMount::default().with_terminal(|_, _| text("VT").test_id("test-vt"));
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
    let artifact = artifact(1, "Exact report bytes");
    let mut terminal = artifact.clone();
    terminal.pane.kind = BlockKind::Terminal(terminal.pane.owner.proc_id);
    terminal.pane.block = BlockRef::for_kind(terminal.pane.block.session_id, &terminal.pane.kind);
    terminal.text = None;
    for (block, place) in [
        (terminal, BlockPlacement::Replace),
        (artifact.clone(), BlockPlacement::Right),
    ] {
        display_command(
            &mount,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block,
                place,
                scope: Some(artifact.pane.block.session_id),
                focus: false,
            },
        )
        .unwrap();
    }
    let native_node = |driver: &HeadlessDriver| {
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .test_ids("test-vt")[0]
    };
    let terminal = native_node(&driver);
    let gap = bounds(&driver, window, "pane-gap-");
    assert_eq!(gap.w, crate::design::tokens::PANE_GAP as f32);
    driver
        .app_mut()
        .update_window(window, |w| w.focus("pane-gap-"))
        .unwrap();
    driver
        .dispatch(
            window,
            Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                Key::Right,
                Modifiers::empty(),
            ))),
        )
        .unwrap();
    assert!(bounds(&driver, window, "pane-gap-").x > gap.x);
    update_appearance(
        &mount,
        driver.app_mut(),
        window,
        ClientAppearancePrefs {
            pane_style: PaneStyle::Compact,
            ..ClientAppearancePrefs::default()
        },
    )
    .unwrap();
    assert_eq!(
        bounds(&driver, window, "pane-gap-").w,
        crate::design::tokens::COMPACT_PANE_GAP as f32
    );
    assert_eq!(native_node(&driver), terminal);
    assert!(capture_pane(&mount, driver.app_mut(), window, &artifact.pane).is_ok());

    let shell = mount.get(window).unwrap();
    driver
        .app_mut()
        .update_window(window, |w| shell.run(w, Action::Zoom))
        .unwrap();
    assert_eq!(native_node(&driver), terminal);
    assert!(matches!(
        capture_pane(&mount, driver.app_mut(), window, &artifact.pane),
        Err(WindowError::PaneChanged)
    ));
    driver
        .app_mut()
        .update_window(window, |w| shell.run(w, Action::Zoom))
        .unwrap();
    assert_eq!(native_node(&driver), terminal);
    assert!(capture_pane(&mount, driver.app_mut(), window, &artifact.pane).is_ok());
}

#[test]
fn schedule_anchor_appears_only_for_a_catalog_and_peek_pins_into_the_canvas() {
    use octoii_core::schedule::{
        Schedule, ScheduleId, ScheduleSource, ScheduleTarget, ScheduleView, Trigger,
    };

    let display = WindowMount::default();
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(display.clone())).unwrap()[0];
    driver
        .app_mut()
        .update_window(window, |w| {
            dispatch_action(
                &display,
                w,
                window,
                Action::SetChrome {
                    mode: ChromeMode::Sidebar {
                        collapsed: false,
                        radar_only: false,
                    },
                },
            );
        })
        .unwrap();
    let ids = |driver: &HeadlessDriver, id: &str| {
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .test_ids(id)
            .len()
    };
    assert_eq!(ids(&driver, "schedules-sidebar-anchor"), 0);
    let rows = vec![ScheduleView {
        schedule: Schedule {
            id: ScheduleId([7; 16]),
            session: SessionId([6; 16]),
            title: "Reminder".into(),
            host: display.host,
            trigger: Trigger::Once { at_ms: 60_000 },
            target: ScheduleTarget::Notify {
                title: "Reminder".into(),
                body: "Check reports".into(),
            },
            policy: Default::default(),
            source: ScheduleSource::User,
            enabled: true,
        },
        next_at_ms: Some(60_000),
        runs: 0,
        recent: Vec::new(),
    }];
    publish_schedules(&display, driver.app_mut(), window, rows, 1).unwrap();
    assert_eq!(ids(&driver, "schedules-sidebar-anchor"), 1);
    press(&mut driver, window, "schedules-sidebar-anchor");
    assert_eq!(ids(&driver, "schedule-list"), 1);
    press(&mut driver, window, "workspace-tool-pin");
    assert_eq!(ids(&driver, "workspace-tool-pane"), 1);
    assert_eq!(ids(&driver, "schedule-list"), 1);
    press(&mut driver, window, "schedule-new");
    assert_eq!(ids(&driver, "schedule-form"), 1);
    publish_schedules(&display, driver.app_mut(), window, Vec::new(), 2).unwrap();
    assert_eq!(ids(&driver, "schedules-sidebar-anchor"), 0);
}

#[test]
fn memory_docblock_reads_and_saves_the_exact_note_identity_and_metadata() {
    use octoii_core::{
        Syscall, SyscallReply,
        memory::{MemoryNote, MemoryReply, MemoryRequest, MemoryScope, MemorySummary, NoteAuthor},
    };

    let display = WindowMount::default();
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(display.clone())).unwrap()[0];
    driver
        .app_mut()
        .update_window(window, |w| {
            dispatch_action(&display, w, window, Action::OpenMemory)
        })
        .unwrap();
    let call = |driver: &mut HeadlessDriver| {
        let Some(Intent::Tool(call)) = take_intent(&display, driver.app_mut(), window).unwrap()
        else {
            panic!("missing tool request")
        };
        (call.id, call.into_syscall(1))
    };
    let (list, request) = call(&mut driver);
    assert!(matches!(
        request,
        Syscall::Memory {
            request: MemoryRequest::List { .. }
        }
    ));
    let note = MemoryNote {
        id: "notes.fixture".into(),
        scope: MemoryScope::Global,
        pinned: true,
        title: "Fixture".into(),
        body: "**Authoritative** Markdown".into(),
        tags: vec!["docs".into(), "work".into()],
        updated_by: NoteAuthor::Human,
        updated_at_ms: 4,
        last_hit_at_ms: 5,
    };
    complete_tool(
        &display,
        driver.app_mut(),
        window,
        list,
        Ok(SyscallReply::Memory(MemoryReply::Notes(vec![
            MemorySummary {
                id: note.id.clone(),
                scope: note.scope,
                pinned: note.pinned,
                title: note.title.clone(),
                tags: note.tags.clone(),
                updated_by: note.updated_by,
                updated_at_ms: note.updated_at_ms,
                last_hit_at_ms: note.last_hit_at_ms,
                archived_at_ms: None,
            },
        ]))),
    )
    .unwrap();
    press(&mut driver, window, "memory-note-open");
    let (get, request) = call(&mut driver);
    assert!(
        matches!(request, Syscall::Memory { request: MemoryRequest::Get { context, id } } if context.scope == Some(note.scope) && id == note.id)
    );
    complete_tool(
        &display,
        driver.app_mut(),
        window,
        get,
        Ok(SyscallReply::Memory(MemoryReply::Note {
            note: note.clone(),
            archived_at_ms: None,
        })),
    )
    .unwrap();
    assert_eq!(
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .test_ids("memory-doc-block")
            .len(),
        1
    );
    press(&mut driver, window, "memory-note-edit");
    press(&mut driver, window, "memory-note-save");
    let (_, request) = call(&mut driver);
    let Syscall::Memory {
        request: MemoryRequest::Set { note: draft },
    } = request
    else {
        panic!("missing memory save")
    };
    assert_eq!(
        (draft.id, draft.scope, draft.body, draft.tags, draft.pinned),
        (note.id, note.scope, note.body, note.tags, note.pinned)
    );
}

#[test]
fn new_memory_note_can_choose_an_empty_repository_scope() {
    use octoii_core::{
        SessionRecord, Syscall, SyscallReply,
        memory::{MemoryReply, MemoryRequest, MemoryScope, RepoFingerprint},
    };

    let display = WindowMount::default();
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(display.clone())).unwrap()[0];
    let shell = display.get(window).unwrap();
    let session = SessionId([4; 16]);
    let workspace = WorkspaceId([5; 16]);
    driver
        .app_mut()
        .update_window(window, |w| {
            let mut state = w.get(shell.state);
            state.window.activate_session(display.host, session);
            w.set(shell.state, state);
            w.set(
                shell.snapshot,
                WindowSnapshot {
                    sessions: vec![SessionRecord {
                        id: session,
                        workspace,
                        title: "Repository session".into(),
                        created_ms: 1,
                    }],
                    ..WindowSnapshot::default()
                },
            );
            dispatch_action(&display, w, window, Action::OpenMemory)
        })
        .unwrap();
    let Some(Intent::Tool(list)) = take_intent(&display, driver.app_mut(), window).unwrap() else {
        panic!("missing memory list")
    };
    complete_tool(
        &display,
        driver.app_mut(),
        window,
        list.id,
        Ok(SyscallReply::Memory(MemoryReply::Notes(Vec::new()))),
    )
    .unwrap();
    press(&mut driver, window, "memory-note-new");
    let Some(Intent::Tool(scopes)) = take_intent(&display, driver.app_mut(), window).unwrap()
    else {
        panic!("missing scope lookup")
    };
    let id = scopes.id;
    assert!(matches!(
        scopes.into_syscall(1),
        Syscall::Memory {
            request: MemoryRequest::Scopes { workspace: Some(requested) }
        } if requested == workspace
    ));
    complete_tool(
        &display,
        driver.app_mut(),
        window,
        id,
        Ok(SyscallReply::Memory(MemoryReply::Scopes(vec![
            MemoryScope::Workspace(workspace),
            MemoryScope::Repo(RepoFingerprint([7; 32])),
            MemoryScope::Global,
        ]))),
    )
    .unwrap();
    press(&mut driver, window, "memory-scope-repository");
    assert_eq!(
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .test_ids("memory-markdown-editor")
            .len(),
        1
    );
}

#[test]
fn cited_utf8_range_keeps_its_exact_origin_after_follow_and_failed_send() {
    let display = WindowMount::default();
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(display.clone())).unwrap()[0];
    let origin = artifact(1, "one résumé 界面 three");
    let following = artifact(2, "display updated to another Session");
    let (_, focus) = display_command(
        &display,
        driver.app_mut(),
        window,
        WindowCommand::Open {
            block: origin.clone(),
            place: BlockPlacement::Replace,
            focus: false,
            scope: None,
        },
    )
    .unwrap();
    assert!(!focus);
    assert!(capture_pane(&display, driver.app_mut(), window, &origin.pane).is_ok());
    let excerpt = "résumé 界面";
    let start = origin.text.as_deref().unwrap().find(excerpt).unwrap();
    let end = start + excerpt.len();
    let tree = driver.app().runtime().window(window).unwrap().tree();
    let [region] = tree.test_ids(&pane_test_id(REGION, &origin.pane)) else {
        panic!("missing selectable Artifact")
    };
    let [node] = tree.test_ids(&pane_test_id(CONTENT, &origin.pane)) else {
        panic!("missing Artifact content")
    };
    let selection = (
        tree.guard(*region),
        [
            TextPosition {
                node: *node,
                offset: start,
            },
            TextPosition {
                node: *node,
                offset: end,
            },
        ],
    );
    driver
        .dispatch(
            window,
            Input::Host(HostReply::DocumentSelection {
                selection: Some(selection),
            }),
        )
        .unwrap();
    sync_selection(&display, driver.app_mut(), window).unwrap();
    press(&mut driver, window, "cite-selection");
    display_command(
        &display,
        driver.app_mut(),
        window,
        WindowCommand::FocusFollow {
            enabled: true,
            scope: None,
            focus: false,
        },
    )
    .unwrap();
    let (_, focus) = display_command(
        &display,
        driver.app_mut(),
        window,
        WindowCommand::FollowBlock(following.clone()),
    )
    .unwrap();
    assert!(!focus);
    assert!(matches!(
        capture_pane(&display, driver.app_mut(), window, &origin.pane),
        Err(WindowError::PaneChanged)
    ));
    assert!(capture_pane(&display, driver.app_mut(), window, &following.pane).is_ok());
    press(&mut driver, window, "draft-send");
    let draft = take_submission(&display, driver.app_mut(), window)
        .unwrap()
        .unwrap();
    assert_eq!(draft.owner(), origin.pane.owner);
    assert_eq!(draft.pane.block.session_id, origin.pane.block.session_id);
    assert_eq!(draft.pane.source_cursor, origin.pane.source_cursor);
    assert_eq!(draft.excerpt, excerpt);
    assert_eq!(
        draft.range,
        CiteRange {
            start: start as u32,
            end: end as u32
        }
    );
    complete_submission(
        &display,
        driver.app_mut(),
        window,
        Err("Original process has stopped".into()),
    )
    .unwrap();
    press(&mut driver, window, "draft-send");
    assert_eq!(
        take_submission(&display, driver.app_mut(), window).unwrap(),
        Some(draft)
    );
}

#[test]
fn focus_keeps_the_same_terminal_view_and_close_only_unmounts_it() {
    let mount = WindowMount::default().with_terminal(|_, _| text("VT").test_id("test-vt"));
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
    let mut block = artifact(1, "");
    block.pane.kind = BlockKind::Terminal(block.pane.owner.proc_id);
    block.text = None;
    let pane = block.pane.clone();
    let (_, activated) = display_command(
        &mount,
        driver.app_mut(),
        window,
        WindowCommand::Open {
            block,
            place: BlockPlacement::Replace,
            focus: false,
            scope: None,
        },
    )
    .unwrap();
    assert!(!activated);
    let view = |driver: &HeadlessDriver| {
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .test_ids("test-vt")[0]
    };
    let terminal = view(&driver);
    for _ in 0..2 {
        let shell = mount.get(window).unwrap();
        driver
            .app_mut()
            .update_window(window, |w| shell.run(w, Action::FocusToggle))
            .unwrap();
        assert_eq!(view(&driver), terminal);
        assert_eq!(
            active_terminal_pane(&mount, driver.app_mut(), window).unwrap(),
            Some(pane.clone())
        );
    }
    press(&mut driver, window, &format!("block-close-{}", pane.block));
    assert!(
        active_terminal_pane(&mount, driver.app_mut(), window)
            .unwrap()
            .is_none()
    );
    assert!(
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .test_ids("test-vt")
            .is_empty()
    );
}

#[test]
fn passive_splits_keep_the_exact_primary_block_and_reject_foreign_scope() {
    let mount = WindowMount::default();
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
    let first = artifact(1, "Primary");
    let second = artifact(2, "Split");
    for (block, place) in [
        (first.clone(), BlockPlacement::Replace),
        (second.clone(), BlockPlacement::Right),
    ] {
        let (_, active) = display_command(
            &mount,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block,
                place,
                focus: false,
                scope: None,
            },
        )
        .unwrap();
        assert!(!active);
    }
    let (WindowReply::Status(status), _) =
        display_command(&mount, driver.app_mut(), window, WindowCommand::Status).unwrap()
    else {
        panic!("missing status");
    };
    assert_eq!(status.pane, Some(first.pane.clone()));
    assert_eq!(status.panes, [first.pane.clone(), second.pane]);
    let foreign = artifact(3, "Other");
    assert_eq!(
        display_command(
            &mount,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block: foreign,
                place: BlockPlacement::Replace,
                focus: false,
                scope: Some(first.pane.block.session_id),
            }
        ),
        Err(WindowError::Unauthorized)
    );
}

struct TerminalWindow {
    mount: WindowMount,
    driver: HeadlessDriver,
    window: WindowId,
    snapshot: WindowSnapshot,
    terminal: ProcRecord,
}

impl TerminalWindow {
    fn new() -> Self {
        use octoii_core::{
            AccessMode, DriverKind, ProcId, ProcKind, ProcState, SessionRecord, WorkMode,
        };

        let session = SessionId([1; 16]);
        let terminal = ProcRecord {
            id: ProcId([7; 16]),
            instance_gen: 3,
            display_ref: "p7".into(),
            name: None,
            depth: 0,
            budget: Default::default(),
            isolation: Default::default(),
            session_id: session,
            kind: ProcKind::Command,
            spawned_by: None,
            host: HostId::from_verification_bytes([0; 32]),
            driver: DriverKind::Pty { agent: None },
            provider_binding: None,
            account_source: Default::default(),
            access_mode: AccessMode::Auto,
            work_mode: WorkMode::Execute,
            state: ProcState::Running,
            cwd_hint: "/work/project".into(),
            created_ms: 0,
            exited_ms: None,
        };
        let snapshot = WindowSnapshot {
            sessions: vec![SessionRecord {
                id: session,
                workspace: WorkspaceId([1; 16]),
                title: "Terminal project".into(),
                created_ms: 0,
            }],
            processes: vec![terminal.clone()],
            ..WindowSnapshot::default()
        };
        let mount = WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
        update(&mount, driver.app_mut(), window, snapshot.clone()).unwrap();
        let mut block = artifact(1, "");
        block.pane.kind = BlockKind::Terminal(terminal.id);
        block.pane.owner = terminal.instance();
        block.pane.block = BlockRef::for_kind(session, &block.pane.kind);
        block.text = None;
        display_command(
            &mount,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block,
                place: BlockPlacement::Replace,
                scope: Some(session),
                focus: false,
            },
        )
        .unwrap();
        Self {
            mount,
            driver,
            window,
            snapshot,
            terminal,
        }
    }

    fn apply(&mut self, frame: octoii_core::TerminalActivityFrame, foreground: bool) {
        apply_terminal_activity(
            &self.mount,
            self.driver.app_mut(),
            self.window,
            frame,
            foreground,
        )
        .unwrap();
    }

    fn publish(&mut self, snapshot: WindowSnapshot) {
        update(&self.mount, self.driver.app_mut(), self.window, snapshot).unwrap();
    }

    fn contains(&self, phrase: &str) -> bool {
        let tree = self
            .driver
            .app()
            .runtime()
            .window(self.window)
            .unwrap()
            .tree();
        tree.subtree(tree.root()).any(|node| {
            tree.is_shown(node)
                && tree
                    .text(node)
                    .is_some_and(|slot| slot.text.contains(phrase))
        })
    }

    fn run(&mut self, action: Action) {
        let shell = self.mount.get(self.window).unwrap();
        self.driver
            .app_mut()
            .update_window(self.window, |w| shell.run(w, action))
            .unwrap();
    }

    fn take(&mut self) -> Option<Intent> {
        take_intent(&self.mount, self.driver.app_mut(), self.window).unwrap()
    }

    fn notice(&self) -> octoii_core::TerminalNotice {
        octoii_core::TerminalNotice {
            target: self.terminal.instance(),
            session: self.terminal.session_id,
            title: Some("Private terminal title".into()),
            body: "Workspace-specific result".into(),
        }
    }
}

#[test]
fn terminal_feed_updates_native_tabs_and_radar_with_exact_metadata_lifetime() {
    use octoii_core::{
        TerminalActivity, TerminalActivityFrame as Frame, TerminalMetadata, TerminalProgress,
        TerminalProgressState as Progress, TerminalShellBoundary as Boundary,
    };

    let mut fixture = TerminalWindow::new();
    let target = fixture.terminal.instance();
    let session = fixture.terminal.session_id;
    let mut activity = TerminalActivity {
        target,
        session,
        metadata: TerminalMetadata {
            progress: Some(TerminalProgress {
                state: Progress::Paused,
                percent: Some(27),
            }),
            ..TerminalMetadata::default()
        },
        boundary: Some(Boundary::CommandFinished { exit_code: Some(7) }),
    };
    fixture.apply(Frame::Snapshot(vec![activity.clone()]), false);
    fixture.run(Action::Activity);
    assert!(fixture.contains("Terminal progress paused · 27%"));
    assert!(fixture.take().is_none());

    fixture.publish(WindowSnapshot {
        unavailable: true,
        ..WindowSnapshot::default()
    });
    fixture.publish(fixture.snapshot.clone());
    assert!(fixture.contains("Terminal progress paused · 27%"));
    fixture.run(Action::SetChrome {
        mode: ChromeMode::Sidebar {
            collapsed: false,
            radar_only: false,
        },
    });
    fixture.run(Action::Activity);
    assert!(fixture.contains("Terminal progress paused · 27%"));

    activity.metadata.progress = Some(TerminalProgress {
        state: Progress::Clear,
        percent: None,
    });
    fixture.apply(Frame::Updated(activity.clone()), true);
    assert!(fixture.contains("Command exited with status 7"));
    assert!(fixture.take().is_none());
    activity.boundary = Some(Boundary::CommandExecuted);
    fixture.apply(Frame::Updated(activity.clone()), true);
    assert!(fixture.contains("Command running"));

    fixture.apply(Frame::Removed(target), true);
    assert!(!fixture.contains("Command running"));
    fixture.apply(Frame::Updated(activity.clone()), true);
    assert!(fixture.contains("Command running"));
    fixture.apply(Frame::Snapshot(Vec::new()), true);
    assert!(!fixture.contains("Command running"));

    let mut snapshot = fixture.snapshot.clone();
    snapshot.processes[0].instance_gen += 1;
    fixture.publish(snapshot);
    fixture.apply(Frame::Updated(activity), false);
    assert!(!fixture.contains("Command running"));
    assert!(fixture.take().is_none());
}

#[test]
fn terminal_notice_is_generic_background_only_and_never_focuses_a_pane() {
    use octoii_core::{ProcId, TerminalActivityFrame as Frame};

    let mut fixture = TerminalWindow::new();
    let original =
        active_terminal_pane(&fixture.mount, fixture.driver.app_mut(), fixture.window).unwrap();
    let notice = fixture.notice();
    fixture.apply(Frame::Notification(notice.clone()), true);
    assert!(fixture.take().is_none());
    assert!(!fixture.contains("Private terminal title"));

    fixture.apply(Frame::Notification(notice.clone()), false);
    assert_eq!(
        fixture.take(),
        Some(Intent::Notify {
            instance: notice.target,
            summary: "Terminal notification".into()
        }),
    );

    let mut sibling = fixture.terminal.clone();
    sibling.id = ProcId([8; 16]);
    sibling.display_ref = "p8".into();
    let mut snapshot = fixture.snapshot.clone();
    snapshot.processes.push(sibling.clone());
    fixture.publish(snapshot);
    let mut background = notice.clone();
    background.target = sibling.instance();
    fixture.apply(Frame::Notification(background.clone()), true);
    assert_eq!(
        fixture.take(),
        Some(Intent::Notify {
            instance: background.target,
            summary: "Terminal notification".into()
        }),
    );
    fixture.run(Action::Activity);
    assert!(fixture.contains("Working · Private terminal title · Workspace-specific result"));

    let mut wrong_session = background.clone();
    wrong_session.session = SessionId([2; 16]);
    fixture.apply(Frame::Notification(wrong_session), false);
    assert!(fixture.take().is_none());
    let mut stale = background.clone();
    stale.target.instance_gen -= 1;
    fixture.apply(Frame::Notification(stale), false);
    assert!(fixture.take().is_none());

    approval::mount_security_surface(
        &fixture.mount,
        fixture.driver.app_mut(),
        fixture.window,
        Some(HostSecuritySurface::new(|_| text("Host confirmation"))),
    )
    .unwrap();
    fixture.apply(Frame::Notification(background.clone()), false);
    assert!(fixture.take().is_none());
    approval::mount_security_surface(
        &fixture.mount,
        fixture.driver.app_mut(),
        fixture.window,
        None,
    )
    .unwrap();
    assert!(fixture.take().is_none());

    fixture.apply(Frame::Notification(background), false);
    fixture.apply(Frame::Snapshot(Vec::new()), false);
    assert!(fixture.take().is_none());
    assert_eq!(
        active_terminal_pane(&fixture.mount, fixture.driver.app_mut(), fixture.window).unwrap(),
        original,
    );
    let shell = fixture.mount.get(fixture.window).unwrap();
    fixture
        .driver
        .app_mut()
        .update_window(fixture.window, |w| {
            assert!(w.with(shell.snapshot, |snapshot| {
                snapshot
                    .processes
                    .iter()
                    .all(|proc| proc.state == octoii_core::ProcState::Running)
            }));
        })
        .unwrap();
}

fn browser_fixture(
    target: octoii_core::browser::BrowserTarget,
) -> (MountedBlock, MountedBlock, ProcRecord) {
    use octoii_core::{
        AccessMode, DriverKind, ProcId, ProcKind, ProcState, WorkMode,
        browser::{BrowserHandle, BrowserOwner, BrowserProfile},
    };

    let session = SessionId([17; 16]);
    let process = ProcRecord {
        id: ProcId([18; 16]),
        instance_gen: 4,
        display_ref: "agent".into(),
        name: None,
        depth: 0,
        budget: Default::default(),
        isolation: Default::default(),
        session_id: session,
        kind: ProcKind::Agent,
        spawned_by: None,
        host: HostId([0; 32]),
        driver: DriverKind::Builtin,
        provider_binding: None,
        account_source: Default::default(),
        access_mode: AccessMode::Ask,
        work_mode: WorkMode::Execute,
        state: ProcState::Idle,
        cwd_hint: String::new(),
        created_ms: 0,
        exited_ms: None,
    };
    let mut agent = artifact(17, "");
    agent.pane.kind = BlockKind::Agent(process.id);
    agent.pane.block = BlockRef::for_kind(session, &agent.pane.kind);
    agent.pane.owner = process.instance();
    agent.text = None;

    let handle = BrowserHandle {
        session,
        id: [19; 16],
    };
    let mut browser = artifact(17, "");
    browser.pane.kind = BlockKind::Browser(handle);
    browser.pane.block = BlockRef::for_kind(session, &browser.pane.kind);
    browser.pane.owner = process.instance();
    browser.title = "Browser".into();
    browser.text = None;
    browser.browser = Some(Box::new(BrowserPane {
        handle,
        native_url: "http://127.0.0.1:40000/private-mount-token".into(),
        target,
        profile: BrowserProfile::Ephemeral,
        viewport: None,
        created_by: BrowserOwner::Proc(process.instance()),
        controller: BrowserOwner::Proc(process.instance()),
        revision: 1,
        capture: false,
    }));
    (agent, browser, process)
}

#[test]
fn browser_background_mount_and_toolbar_updates_preserve_focus_and_redact_the_tunnel() {
    use octara::Redacted;
    use octara::model::input::{InteractionEvent, PointerId};
    use octoii_core::browser::{BrowserOwner, BrowserTarget};
    use std::cell::Cell;

    let target = BrowserTarget::HostPort {
        host: HostId([22; 32]),
        port: 8080,
        path: "/docs".into(),
    };
    let (agent, browser, _) = browser_fixture(target);
    let mounts = Rc::new(Cell::new(0));
    let display = WindowMount::default().with_browser({
        let mounts = mounts.clone();
        move |_, _, _| {
            mounts.set(mounts.get() + 1);
            vstack().test_id("browser-native-mock")
        }
    });
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(display.clone())).unwrap()[0];
    let command = |driver: &mut HeadlessDriver, command| {
        display_command(&display, driver.app_mut(), window, command).unwrap()
    };
    command(
        &mut driver,
        WindowCommand::Open {
            block: agent.clone(),
            place: BlockPlacement::Replace,
            scope: None,
            focus: false,
        },
    );
    let (_, focused) = command(
        &mut driver,
        WindowCommand::Open {
            block: browser.clone(),
            place: BlockPlacement::Replace,
            scope: None,
            focus: true,
        },
    );
    assert!(!focused);
    let (WindowReply::Status(status), _) = command(&mut driver, WindowCommand::Status) else {
        panic!("expected active panes")
    };
    assert_eq!(status.pane, Some(agent.pane));
    assert_eq!(status.panes.len(), 2);
    assert_eq!(mounts.get(), 1);
    assert!(matches!(
        capture_pane(&display, driver.app_mut(), window, &browser.pane),
        Err(WindowError::CaptureUnavailable)
    ));

    let reveal_id = pane_test_id("browser-reveal", &browser.pane);
    let reveal_bounds = |driver: &HeadlessDriver| {
        let runtime = driver.app().runtime().window(window).unwrap();
        runtime
            .devtools_node_bounds(runtime.tree().test_ids(&reveal_id)[0])
            .unwrap()
    };
    let opacity = |driver: &HeadlessDriver| {
        let tree = driver.app().runtime().window(window).unwrap().tree();
        tree.visual(tree.test_ids(&reveal_id)[0]).opacity
    };
    assert_eq!(opacity(&driver), 0.0);
    let rail = reveal_bounds(&driver);
    driver
        .dispatch(
            window,
            Input::Interaction(InteractionEvent::PointerMove {
                id: PointerId(1),
                pos: Point::new(rail.x + rail.w / 2.0, rail.y + rail.h / 2.0),
                mods: Modifiers::empty(),
            }),
        )
        .unwrap();
    assert_eq!(opacity(&driver), 1.0);
    driver
        .dispatch(window, Input::Interaction(InteractionEvent::PointerLeave))
        .unwrap();
    assert_eq!(opacity(&driver), 0.0);
    assert_eq!(reveal_bounds(&driver), rail);
    assert_eq!(mounts.get(), 1);

    let mut configuration = *browser.browser.clone().unwrap();
    let handle = configuration.handle;
    press(
        &mut driver,
        window,
        &pane_test_id("browser-ownership", &browser.pane),
    );
    assert!(
        matches!(take_intent(&display, driver.app_mut(), window).unwrap(),
        Some(Intent::Browser { handle: target, revision: 1, action: BrowserAction::TakeControl, .. }) if target == handle)
    );
    configuration.controller = BrowserOwner::Human;
    configuration.revision = 2;
    assert!(
        update_browser_pane(
            &display,
            driver.app_mut(),
            window,
            &browser.pane,
            configuration
        )
        .unwrap()
    );
    let mut navigation = BrowserPresentation {
        revision: 1,
        address: Redacted::new("http://127.0.0.1:40000/private-mount-token".into()),
        can_go_back: true,
        ..Default::default()
    };
    assert!(
        !update_browser_presentation(
            &display,
            driver.app_mut(),
            window,
            &browser.pane,
            &handle,
            navigation.clone()
        )
        .unwrap()
    );
    navigation.revision = 2;
    assert!(
        update_browser_presentation(
            &display,
            driver.app_mut(),
            window,
            &browser.pane,
            &handle,
            navigation
        )
        .unwrap()
    );
    assert_eq!(mounts.get(), 1);
    let tree = driver.app().runtime().window(window).unwrap().tree();
    let [address] = tree.test_ids(&pane_test_id("browser-address", &browser.pane)) else {
        panic!("missing browser address")
    };
    let address = tree
        .editor(*address)
        .expect("browser address editor")
        .value();
    assert!(address.ends_with(":8080/docs"));
    assert!(!address.contains("private-mount-token"));
    press(
        &mut driver,
        window,
        &pane_test_id("browser-back", &browser.pane),
    );
    assert!(
        matches!(take_intent(&display, driver.app_mut(), window).unwrap(),
        Some(Intent::Browser { pane, handle: target, revision: 2, action: BrowserAction::Back }) if pane == browser.pane && target == handle)
    );
    let frame = bounds(
        &driver,
        window,
        &pane_test_id("mounted-block", &browser.pane),
    );
    driver
        .dispatch(
            window,
            Input::Interaction(InteractionEvent::PointerMove {
                id: PointerId(1),
                pos: Point::new(frame.x + frame.w / 2., frame.y + 10.),
                mods: Modifiers::empty(),
            }),
        )
        .unwrap();
    press(
        &mut driver,
        window,
        &format!("block-close-{}", browser.pane.block),
    );
    assert_eq!(
        mounted_browsers(&display, driver.app_mut(), window).unwrap(),
        vec![]
    );
    assert!(
        matches!(take_intent(&display, driver.app_mut(), window).unwrap(),
        Some(Intent::Browser { pane, handle: target, revision: 2, action: BrowserAction::Close }) if pane == browser.pane && target == handle)
    );
    assert!(
        take_intent(&display, driver.app_mut(), window)
            .unwrap()
            .is_none()
    );
}

#[test]
fn browser_cite_stages_only_the_current_verified_artifact_until_the_human_sends() {
    use octoii_core::{SessionRecord, browser::BrowserTarget};

    let (agent, browser, process) =
        browser_fixture(BrowserTarget::Url("https://example.test/".into()));
    let session = process.session_id;
    let composer = process.instance();
    let handle = browser.browser.as_deref().unwrap().handle;
    let display = WindowMount::default().with_browser(|_, _, _| vstack());
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(display.clone())).unwrap()[0];
    update(
        &display,
        driver.app_mut(),
        window,
        WindowSnapshot {
            sessions: vec![SessionRecord {
                id: session,
                workspace: WorkspaceId([1; 16]),
                title: "Cite browser".into(),
                created_ms: 0,
            }],
            processes: vec![process],
            ..WindowSnapshot::default()
        },
    )
    .unwrap();
    for (block, place) in [
        (agent, BlockPlacement::Replace),
        (browser.clone(), BlockPlacement::Right),
    ] {
        display_command(
            &display,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block,
                place,
                scope: None,
                focus: false,
            },
        )
        .unwrap();
    }
    while let Some(intent) = take_intent(&display, driver.app_mut(), window).unwrap() {
        assert!(!matches!(intent, Intent::Browser { .. }));
    }
    press(
        &mut driver,
        window,
        &pane_test_id("browser-cite", &browser.pane),
    );
    let intent = take_intent(&display, driver.app_mut(), window).unwrap();
    let Some(Intent::Browser {
        pane,
        handle: requested,
        revision: 1,
        action:
            BrowserAction::BeginCite {
                composer: destination,
                request_id,
            },
    }) = intent
    else {
        panic!("missing Cite intent: {intent:?}")
    };
    assert_eq!(pane, browser.pane);
    assert_eq!(requested, handle);
    assert_eq!(destination, composer);

    let mut evidence = artifact(17, "Selected element");
    evidence.pane.owner = composer;
    evidence.pane.block = BlockRef::for_kind(session, &evidence.pane.kind);
    let draft = AnchoredDraft::cite(&evidence, CiteRange { start: 0, end: 16 }).unwrap();
    assert!(
        !complete_browser_cite(
            &display,
            driver.app_mut(),
            window,
            &pane,
            &handle,
            request_id + 1,
            Ok(draft.clone())
        )
        .unwrap()
    );
    assert!(
        take_submission(&display, driver.app_mut(), window)
            .unwrap()
            .is_none()
    );
    assert!(
        complete_browser_cite(
            &display,
            driver.app_mut(),
            window,
            &pane,
            &handle,
            request_id,
            Ok(draft.clone())
        )
        .unwrap()
    );
    assert!(
        !complete_browser_cite(
            &display,
            driver.app_mut(),
            window,
            &pane,
            &handle,
            request_id,
            Ok(draft.clone())
        )
        .unwrap()
    );
    assert!(
        take_submission(&display, driver.app_mut(), window)
            .unwrap()
            .is_none()
    );
    let tree = driver.app().runtime().window(window).unwrap().tree();
    let [composer] = tree.test_ids("agent-composer") else {
        panic!("missing destination composer")
    };
    let [tray] = tree.test_ids("citation-draft") else {
        panic!("missing staged citation")
    };
    assert!(tree.subtree(*composer).any(|node| node == *tray));
    assert!(tree.subtree(*tray).any(|node| {
        tree.is_semantically_sensitive(node)
            && tree
                .text(node)
                .is_some_and(|text| text.text.contains(&draft.excerpt))
    }));
    press(&mut driver, window, "draft-send");
    assert_eq!(
        take_submission(&display, driver.app_mut(), window)
            .unwrap()
            .as_deref(),
        Some(&draft)
    );
    assert!(
        take_submission(&display, driver.app_mut(), window)
            .unwrap()
            .is_none()
    );
}

#[test]
fn browser_in_another_session_stays_background_and_remote_close_has_no_echo() {
    use octoii_core::browser::BrowserTarget;

    let (_, browser, _) = browser_fixture(BrowserTarget::Url("https://example.test/".into()));
    let foreground = artifact(40, "The selected session");
    let handle = browser.browser.as_deref().unwrap().handle;
    let display =
        WindowMount::default().with_browser(|_, _, _| vstack().test_id("invisible-browser"));
    let mut driver = HeadlessDriver::default();
    let window = driver.launch(crate::app(display.clone())).unwrap()[0];
    for (block, place) in [
        (foreground.clone(), BlockPlacement::Replace),
        (browser.clone(), BlockPlacement::Peek),
    ] {
        let (_, focus) = display_command(
            &display,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block,
                place,
                scope: None,
                focus: false,
            },
        )
        .unwrap();
        assert!(!focus);
    }
    let (WindowReply::Status(status), _) =
        display_command(&display, driver.app_mut(), window, WindowCommand::Status).unwrap()
    else {
        panic!("expected display status")
    };
    assert_eq!(status.pane, Some(foreground.pane));
    assert!(
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .test_ids("invisible-browser")
            .is_empty()
    );
    assert_eq!(
        mounted_browsers(&display, driver.app_mut(), window).unwrap(),
        vec![(browser.pane.clone(), handle)]
    );
    let stale = BrowserHandle {
        id: [99; 16],
        ..handle
    };
    assert!(
        !remove_browser_pane(&display, driver.app_mut(), window, &browser.pane, &stale).unwrap()
    );
    assert!(
        remove_browser_pane(&display, driver.app_mut(), window, &browser.pane, &handle).unwrap()
    );
    assert!(
        mounted_browsers(&display, driver.app_mut(), window)
            .unwrap()
            .is_empty()
    );
    assert!(
        take_intent(&display, driver.app_mut(), window)
            .unwrap()
            .is_none()
    );
}
