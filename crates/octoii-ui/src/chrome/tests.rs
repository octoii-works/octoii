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
