use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use octara::{HostReply, Input, prelude::*};
use octara_inspect::HeadlessDriver;
use octoii_host::app::backend::watch;
use octoii_host::{
    HostRuntime,
    app::{AppHost, FixtureBackend, fixture_backend::DemoIds},
};
use octoii_protocol::overview::OverviewEvent;
use octoii_ui::{AppShell, bridge::watch_signal};

fn settle(driver: &mut HeadlessDriver) {
    let now = driver.app().runtime().now();
    driver.advance_to(now + Duration::from_millis(16)).unwrap();
}

fn wait_for(driver: &mut HeadlessDriver, predicate: impl Fn(&HeadlessDriver) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !predicate(driver) {
        assert!(
            Instant::now() < deadline,
            "shell did not receive the application update"
        );
        settle(driver);
        thread::yield_now();
    }
}

fn press(driver: &mut HeadlessDriver, surface: SurfaceId, id: &str) {
    let tree = driver.app().runtime().surface(surface).unwrap().tree();
    let target = tree.guard(tree.test_ids(id)[0]);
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
fn fixture_overview_updates_and_opens_a_session_timeline() {
    let fixture = Arc::new(FixtureBackend::demo());
    let host = Arc::new(AppHost::new(
        Arc::new(HostRuntime::new().unwrap()),
        fixture.clone(),
    ));
    let mut driver = HeadlessDriver::default();
    let [surface] = driver.launch(AppShell::new(host).definition()).unwrap()[..] else {
        panic!("expected one Octoii surface");
    };
    let group = format!("host/{}", DemoIds::STUDIO);
    let row = format!("session/{}", DemoIds::WORKING);
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        !tree.test_ids(&group).is_empty() && !tree.test_ids(&row).is_empty()
    });

    let mut record = fixture.snapshot().sessions[&DemoIds::WORKING].clone();
    record.title = "Updated fixture session".into();
    fixture.publish_overview(OverviewEvent::SessionUpdated(record.clone()));
    wait_for(&mut driver, |driver| {
        let tree = driver.app().runtime().surface(surface).unwrap().tree();
        tree.semantics(tree.test_ids(&row)[0])
            .is_some_and(|semantics| semantics.label.as_deref() == Some(record.title.as_str()))
    });
    press(&mut driver, surface, &row);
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
        tree.test_ids("timeline-status").is_empty() && !tree.test_ids(&row).is_empty()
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
