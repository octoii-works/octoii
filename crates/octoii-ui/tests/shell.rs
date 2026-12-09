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
use octoii_ui::{AppShell, bridge::watch_signal, theme::ThemeMode};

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

#[test]
fn compact_home_updates_switches_grouping_and_pushes_session_detail() {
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

    let host_group = format!("host/{}", DemoIds::STUDIO);
    let ws_group = format!("workspace/{}", DemoIds::APP);
    let working_row = format!("session/{}", DemoIds::WORKING);
    let idle_row = format!("session/{}", DemoIds::IDLE);

    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids(&host_group).is_empty() && !tree.test_ids(&working_row).is_empty()
    });

    // Live title update propagates through OverviewStore -> bridge -> UI.
    let mut record = fixture.snapshot().sessions[&DemoIds::WORKING].clone();
    record.title = "Updated fixture session".into();
    fixture.publish_overview(OverviewEvent::SessionUpdated(record.clone()));
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.semantics(tree.test_ids(&working_row)[0])
            .is_some_and(|s| s.label.as_deref() == Some(record.title.as_str()))
    });

    // Toggle By Host -> By Workspace on Compact bottom dock.
    press(&mut driver, surface, "compact-group-toggle");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids(&host_group).is_empty() && !tree.test_ids(&ws_group).is_empty()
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
fn desktop_regular_shell_supports_unrestricted_splits_zoom_and_tabs() {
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

    let working_row = format!("session/{}", DemoIds::WORKING);
    let approval_row = format!("session/{}", DemoIds::APPROVAL);

    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids("desktop-shell").is_empty()
            && !tree.test_ids(&working_row).is_empty()
            && !tree.test_ids("session-title").is_empty()
    });

    // Split horizontally (1 -> 2 panes) and vertically (2 -> 3 panes).
    press(&mut driver, surface, "workspace-split-horizontal");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 2
    });

    press(&mut driver, surface, "workspace-split-vertical");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 3
    });

    // Open another session in the newly focused 3rd pane.
    press(&mut driver, surface, &approval_row);
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title")
            .iter()
            .filter_map(|&node| tree.text(node))
            .any(|text| text.text.as_ref() == "Deploy to staging")
    });

    // Zoom focused pane -> only 1 pane rendered; toggle again -> all 3 restored.
    press(&mut driver, surface, "workspace-toggle-zoom");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 1
    });
    press(&mut driver, surface, "workspace-toggle-zoom");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 3
    });

    // Create a fresh tab (1 pane), verify tab switch works cleanly.
    press(&mut driver, surface, "workspace-new-tab");
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.test_ids("session-title").len() == 1
    });

    // Open & close Settings overlay.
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
