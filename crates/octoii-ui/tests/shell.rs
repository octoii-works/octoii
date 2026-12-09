use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use octara::{HostReply, Input, prelude::*};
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
            && tree
                .test_ids("timeline-status")
                .first()
                .and_then(|&node| tree.text(node))
                .is_some_and(|text| text.text.as_ref() == "Turns: 1")
    });

    press(&mut driver, surface, "back-to-sessions");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("timeline-status").is_empty() && !tree.test_ids(&working_row).is_empty()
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
