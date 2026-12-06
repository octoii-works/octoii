use super::*;
use octara::{model::input::HostReply, runtime::Input};
use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

fn artifact(id: u8, text: &str) -> MountedBlock {
    serde_json::from_value(serde_json::json!({
            "pane": {
                "block": {"session_id": vec![id;16], "id": vec![id+1;16]},
                "kind": {"artifact": format!("report-{id}")},
                "recorded": null,
                "owner": {"proc_id": vec![id;16], "instance_gen": 8},
                "source_cursor": {"volume": vec![id;16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![id;32]},
            },
            "title": format!("Report {id}"),
            "text": text,
        })).unwrap()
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
        press(&mut driver, window, "focus-toggle");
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
    assert!(fixture.contains("Terminal project · Terminal progress paused · 27%"));
    assert!(fixture.take().is_none());

    fixture.publish(WindowSnapshot {
        unavailable: true,
        ..WindowSnapshot::default()
    });
    fixture.publish(fixture.snapshot.clone());
    assert!(fixture.contains("Terminal project · Terminal progress paused · 27%"));
    fixture.run(Action::SetChrome {
        mode: ChromeMode::Sidebar {
            collapsed: false,
            radar_only: false,
        },
    });
    assert!(fixture.contains("Terminal progress paused · 27%"));
    fixture.run(Action::RadarToggle);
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
    fixture.run(Action::RadarToggle);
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
