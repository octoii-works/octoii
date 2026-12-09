use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use octara::{
    HostReply, Input,
    model::interaction::input::{
        Button as PointerButton, InteractionEvent, Modifiers, PointerId, PointerKind,
    },
    prelude::*,
};
use octara_inspect::HeadlessDriver;
use octoii_host::{
    HostRuntime,
    app::{AppHost, FixtureBackend, backend::watch, fixture_backend::DemoIds},
};
use octoii_protocol::overview::OverviewEvent;
use octoii_ui::{AppShell, bridge::watch_signal, overview::OVERVIEW_LIST_ID, theme::ThemeMode};

fn settle(driver: &mut HeadlessDriver) {
    let now = driver.app().runtime().now();
    driver.advance_to(now + Duration::from_millis(16)).unwrap();
}

fn wait_for(driver: &mut HeadlessDriver, predicate: impl Fn(&HeadlessDriver) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !predicate(driver) {
        assert!(
            Instant::now() < deadline,
            "shell did not receive the expected application update"
        );
        settle(driver);
        thread::yield_now();
    }
}

fn press(driver: &mut HeadlessDriver, surface: SurfaceId, id: &str) {
    let tree = driver.app().runtime().surface(surface).unwrap().tree();
    let nodes = tree.test_ids(id);
    assert!(!nodes.is_empty(), "missing test_id {id}");
    let target = tree.guard(nodes[0]);
    let receipt = driver
        .dispatch(
            surface,
            Input::Host(HostReply::SemanticAction {
                target,
                action: SemanticAction::Activate,
            }),
        )
        .unwrap();
    assert!(receipt.handled, "{id} should accept semantic activation");
}

fn click_node(driver: &mut HeadlessDriver, surface: SurfaceId, id: &str) {
    settle(driver);
    let (center, target) = {
        let surf = driver.app().runtime().surface(surface).unwrap();
        let tree = surf.tree();
        let nodes = tree.test_ids(id);
        assert!(!nodes.is_empty(), "missing test_id {id}");
        let rect = surf
            .devtools_node_bounds(nodes[0])
            .unwrap_or_else(|| panic!("missing layout bounds for {id}"));
        let center = Point::new(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
        let target = surf
            .hit_test(center)
            .unwrap_or_else(|| panic!("hit_test missed {id} at {center:?}"));
        (center, target)
    };
    driver
        .dispatch(
            surface,
            Input::Interaction(InteractionEvent::PointerDown {
                id: PointerId(1),
                kind: PointerKind::Mouse,
                target,
                pos: center,
                button: PointerButton::Primary,
                mods: Modifiers::default(),
            }),
        )
        .unwrap();
    driver
        .dispatch(
            surface,
            Input::Interaction(InteractionEvent::PointerUp {
                id: PointerId(1),
                target: Some(target),
                pos: center,
                mods: Modifiers::default(),
            }),
        )
        .unwrap();
    settle(driver);
}

fn row_id(session: octoii_core::SessionId) -> String {
    format!("{OVERVIEW_LIST_ID}-row-{session}")
}

#[test]
fn compact_native_list_updates_switches_grouping_and_pushes_session_detail() {
    let fixture = Arc::new(FixtureBackend::demo());
    let host = Arc::new(AppHost::new(
        Arc::new(HostRuntime::new().unwrap()),
        fixture.clone(),
    ));
    let mut driver = HeadlessDriver::default();
    let [surface] = driver
        .launch(
            AppShell::new(host)
                .with_viewport(Size::new(390.0, 844.0))
                .with_theme(ThemeMode::Light)
                .definition(),
        )
        .unwrap()[..]
    else {
        panic!("expected one Octoii surface");
    };

    let host_ws_section = format!(
        "{OVERVIEW_LIST_ID}-section-host/{}/workspace/{}",
        DemoIds::STUDIO,
        DemoIds::APP
    );
    let ws_section = format!("{OVERVIEW_LIST_ID}-section-workspace/{}", DemoIds::APP);
    let working_row = row_id(DemoIds::WORKING);
    let idle_row = row_id(DemoIds::IDLE);

    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids(&host_ws_section).is_empty() && !tree.test_ids(&working_row).is_empty()
    });

    // Live title update propagates through OverviewStore -> bridge -> NativeList.
    let mut record = fixture.snapshot().sessions[&DemoIds::WORKING].clone();
    record.title = "Updated fixture session".into();
    fixture.publish_overview(OverviewEvent::SessionUpdated(record.clone()));
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids(&working_row)
            .first()
            .and_then(|&node| tree.semantics(node))
            .and_then(|s| s.label.as_deref())
            .is_some_and(|label| label.contains(record.title.as_str()))
    });

    // Toggle By Host -> By Workspace on Compact bottom dock.
    press(&mut driver, surface, "compact-group-toggle");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids(&host_ws_section).is_empty() && !tree.test_ids(&ws_section).is_empty()
    });

    // Toggle Focused filter: hides idle session while keeping working session.
    press(&mut driver, surface, "compact-focus-toggle");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids(&idle_row).is_empty() && !tree.test_ids(&working_row).is_empty()
    });

    // Push into Session Detail, verify Timeline, then return Home.
    press(&mut driver, surface, &working_row);
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title")
            .first()
            .and_then(|&node| tree.text(node))
            .is_some_and(|text| text.text.as_ref() == record.title)
            && !tree.test_ids("timeline-turn-0").is_empty()
            && !tree.test_ids("thread-timeline").is_empty()
    });

    press(&mut driver, surface, "back-to-sessions");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("thread-timeline").is_empty() && !tree.test_ids(&working_row).is_empty()
    });
}

#[test]
fn desktop_rex_shell_supports_native_sidebar_unrestricted_splits_zoom_and_palette() {
    let fixture = Arc::new(FixtureBackend::demo());
    let host = Arc::new(AppHost::new(
        Arc::new(HostRuntime::new().unwrap()),
        fixture.clone(),
    ));
    let mut driver = HeadlessDriver::default();
    let [surface] = driver
        .launch(
            AppShell::new(host)
                .with_viewport(Size::new(1360.0, 880.0))
                .with_theme(ThemeMode::Dark)
                .definition(),
        )
        .unwrap()[..]
    else {
        panic!("expected one Octoii surface");
    };

    let working_row = row_id(DemoIds::WORKING);
    let approval_row = row_id(DemoIds::APPROVAL);

    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("desktop-shell").is_empty()
            && !tree.test_ids(&working_row).is_empty()
            && !tree.test_ids("session-title").is_empty()
    });

    // Split horizontally (1 -> 2 panes) and vertically (2 -> 3 panes) via Rex pane micro-buttons.
    press(&mut driver, surface, "pane-split-h/pane-1");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 2
    });

    // Newly split focused pane is pane-4 (pane-1, tab-2, split-3, pane-4).
    press(&mut driver, surface, "pane-split-v/pane-4");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 3
    });

    // Select another session from native Sidebar list into the focused 3rd pane.
    press(&mut driver, surface, &approval_row);
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title")
            .iter()
            .filter_map(|&node| tree.text(node))
            .any(|text| text.text.as_ref() == "Deploy to staging")
    });

    // Zoom focused pane (pane-6) -> 1 pane; unzoom -> 3 panes.
    press(&mut driver, surface, "pane-zoom/pane-6");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 1
    });
    press(&mut driver, surface, "pane-zoom/pane-6");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 3
    });

    // Open & close ⌘K command palette.
    press(&mut driver, surface, "workspace-quick-switch");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("quick-switcher-overlay").is_empty()
    });
    press(&mut driver, surface, "workspace-quick-switch");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("quick-switcher-overlay").is_empty()
    });

    // Open & close native Settings sheet.
    press(&mut driver, surface, "desktop-settings-button");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("settings-overlay").is_empty()
    });
    press(&mut driver, surface, "settings-close");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("settings-overlay").is_empty()
    });
}

#[test]
fn watch_publication_wakes_octara_and_retirement_drops_the_receiver() {
    let (source, receiver) = watch::channel("Before");
    let mut driver = HeadlessDriver::default();
    let surface = driver
        .app_mut()
        .open_surface(SurfaceOptions::default(), move |build| {
            let state = watch_signal(build, receiver);
            text(move |read: &mut ReadCx<'_>| read.get(state)).test_id("watch-value")
        })
        .unwrap();
    settle(&mut driver);

    let (wake, woken) = mpsc::sync_channel(1);
    driver
        .app_mut()
        .runtime_mut()
        .set_wake(Some(Arc::new(move || {
            let _ = wake.try_send(());
        })));
    assert_eq!(source.receiver_count(), 1);
    source.send_replace("After");
    woken
        .recv_timeout(Duration::from_secs(2))
        .expect("watch publication must wake the host");
    settle(&mut driver);
    let tree = driver.app().runtime().surface(surface).unwrap().tree();
    assert_eq!(
        tree.text(tree.test_ids("watch-value")[0])
            .unwrap()
            .text
            .as_ref(),
        "After"
    );

    driver.app_mut().close_surface(surface).unwrap();
    assert_eq!(source.receiver_count(), 0);
}

#[test]
fn thread_stage_h4_2_supports_runfold_inline_diff_and_sensitive_action_dock() {
    let fixture = Arc::new(FixtureBackend::demo());
    let host = Arc::new(AppHost::new(
        Arc::new(HostRuntime::new().unwrap()),
        fixture.clone(),
    ));
    let mut driver = HeadlessDriver::default();
    let [surface] = driver
        .launch(
            AppShell::new(host)
                .with_viewport(Size::new(1360.0, 880.0))
                .with_theme(ThemeMode::Dark)
                .definition(),
        )
        .unwrap()[..]
    else {
        panic!("expected one Octoii surface");
    };

    // 1. Default selected session (WORKING): Live Working strip, Child Approval strip, Composer.
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("thread-working-strip").is_empty()
            && !tree.test_ids("child-approvals-strip").is_empty()
            && !tree.test_ids("thread-composer").is_empty()
    });

    // Click blocked child approval strip -> switches focus to Verifier and mounts `.sensitive()` Action Dock!
    let child_btn = format!("child-approval-{}", DemoIds::CHILD_PROC.proc_id);
    press(&mut driver, surface, &child_btn);
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("action-dock").is_empty() && !tree.test_ids("approval-approve").is_empty()
    });

    // 2. Switch to DELIVERY session -> Settled 1-Line RunFold expands to show borderless StepInlineDiff!
    let delivery_row = row_id(DemoIds::DELIVERY);
    press(&mut driver, surface, &delivery_row);
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("run-fold-toggle-0").is_empty()
    });
    press(&mut driver, surface, "run-fold-toggle-0");
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("inline-diff-app.rs").is_empty()
    });

    // 3. Switch to APPROVAL session -> 2-item `.sensitive()` Action Dock pager (Approval + WorkspaceConfigReview).
    let approval_row = row_id(DemoIds::APPROVAL);
    press(&mut driver, surface, &approval_row);
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("action-dock").is_empty()
            && !tree.test_ids("action-dock-pager").is_empty()
            && !tree.test_ids("approval-details-toggle").is_empty()
    });
    // Verify SecuritySurface invariant: `.sensitive()` blocks semantic automation on approval actions!
    {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        let approve_node = tree.test_ids("approval-approve")[0];
        assert!(
            tree.is_semantically_sensitive(approve_node),
            "approval CTA must live inside a .sensitive() SecuritySurface"
        );
        let target = tree.guard(approve_node);
        let receipt = driver
            .dispatch(
                surface,
                Input::Host(HostReply::SemanticAction {
                    target,
                    action: SemanticAction::Activate,
                }),
            )
            .unwrap();
        assert!(
            !receipt.handled,
            "semantic automation must not activate approval buttons inside .sensitive()"
        );
    }

    // Explicit pointer clicks expand Review Digest details and approve the ticket.
    click_node(&mut driver, surface, "approval-details-toggle");
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("approval-details").is_empty()
    });
    click_node(&mut driver, surface, "approval-approve");
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        // After approving the ticket, only WorkspaceConfigReview remains (pager disappears).
        tree.test_ids("action-dock-pager").is_empty()
            && !tree.test_ids("workspace-config-approve").is_empty()
    });

    // 4. Switch to QUESTION & SECRET sessions -> verify dedicated interactive & masked inputs.
    let question_row = row_id(DemoIds::QUESTION);
    press(&mut driver, surface, &question_row);
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("question-input").is_empty()
    });

    let secret_row = row_id(DemoIds::SECRET);
    press(&mut driver, surface, &secret_row);
    wait_for(&mut driver, |d| {
        let tree = d.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("secret-input").is_empty()
    });
}

#[test]
fn wide_mobile_keeps_one_detail_and_ignores_desktop_split_commands() {
    use octara::model::scene::geometry::SurfaceViewport;
    use octoii_ui::ShellPlatform;

    let mut driver = HeadlessDriver::default();
    let [surface] = driver
        .launch(
            AppShell::fixture()
                .unwrap()
                .with_platform(ShellPlatform::Mobile)
                .with_viewport(Size::new(951.0, 669.0))
                .definition(),
        )
        .unwrap()[..]
    else {
        panic!("expected one surface")
    };
    let mut viewport = SurfaceViewport::new(Size::new(951.0, 669.0), 3.0);
    viewport.horizontal_size_class = Some(SizeClass::Regular);
    viewport.vertical_size_class = Some(SizeClass::Regular);
    viewport.safe_area = Some(Rect::new(0.0, 0.0, 899.0, 635.0));
    driver
        .dispatch(surface, Input::Host(HostReply::ViewportChanged(viewport)))
        .unwrap();
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("wide-mobile-detail").len() == 1
            && !tree.test_ids(&row_id(DemoIds::WORKING)).is_empty()
    });

    let bounds = |driver: &mut HeadlessDriver, id: &str| {
        let node = driver
            .app()
            .runtime()
            .surface(surface)
            .unwrap()
            .tree()
            .test_ids(id)[0];
        driver
            .with_sampled_frame(surface, |frame| frame.visual_bounds(node))
            .unwrap()
            .unwrap()
    };
    let stage = bounds(&mut driver, "wide-mobile-stage");
    let sidebar = bounds(&mut driver, "wide-sidebar-header");
    let detail = bounds(&mut driver, "wide-detail-header");
    assert_eq!(stage.y, 14.0);
    assert_eq!(669.0 - stage.bottom(), stage.y);
    assert_eq!((sidebar.y, sidebar.h), (detail.y, detail.h));
    assert_eq!(sidebar.h, 42.0);

    driver
        .app_mut()
        .update_surface(surface, |write| {
            write.request_command("octoii.split-horizontal");
            write.request_command("octoii.new-tab");
        })
        .unwrap();
    settle(&mut driver);
    let tree = driver.app().runtime().surface(surface).unwrap().tree();
    assert!(tree.test_ids("desktop-shell").is_empty());
    assert!(tree.test_ids("desktop-workspace-toolbar").is_empty());
    assert!(tree.test_ids("pane-split-h/pane-1").is_empty());
    assert_eq!(tree.test_ids("session-title").len(), 1);

    let mut portrait = SurfaceViewport::new(Size::new(440.0, 956.0), 3.0);
    portrait.horizontal_size_class = Some(SizeClass::Compact);
    portrait.vertical_size_class = Some(SizeClass::Regular);
    driver
        .dispatch(surface, Input::Host(HostReply::ViewportChanged(portrait)))
        .unwrap();
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("compact-home").is_empty() && tree.test_ids("session-title").is_empty()
    });
}
