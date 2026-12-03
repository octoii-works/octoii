use octara::AppDefinition;
use octara_inspect::{
    replay::Replay,
    repro::{Archive, CycleRecord, Initial},
};

use super::*;

const ENTRY: &str = "octoii_desktop::ui_tests::replay::definition";
const SECRET_NAME: &str = "replay-fixture";
const SENTINEL: &str = "m3-archive-secret-sentinel-81c2";
const ARCHIVE: &[u8] = include_bytes!("fixtures/workbench.octara-repro");

fn definition(runtime: &RuntimeHandle) -> AppDefinition {
    fixture_app(
        runtime.clone(),
        Arc::new(FixturePlatform::default()),
        octara_modules::notifications::mock(),
    )
}

fn record(runtime: &RuntimeHandle) -> Archive {
    let namespace = [0x6f63746f, 0x726570726f];
    let mut driver = HeadlessDriver::with_namespace(namespace, Default::default());
    driver
        .app_mut()
        .runtime_mut()
        .set_system_preferences(SystemPreferences {
            color_scheme: ColorScheme::Dark,
            reduced_motion: true,
            ..Default::default()
        })
        .unwrap();
    let mut initial = Initial::capture(driver.app());
    let windows = driver.launch(definition(runtime)).unwrap();
    let [window] = windows[..] else {
        panic!("the workbench fixture has one window");
    };
    initial.capture_mount(driver.app(), 0);

    let mut trace = Replay::new(namespace);
    let input = Input::Interaction(InteractionEvent::WindowActive(true));
    trace.record_input(driver.app(), window, &input);
    let active = driver.dispatch(window, input).unwrap();
    let mut cycles = vec![CycleRecord::new(driver.app().runtime().now(), active)];

    let observe = || AgentRequest::new(Some(window), AgentCommand::Observe);
    let snapshot = driver.execute(observe()).snapshot.unwrap();
    let target = node(&snapshot, "sidebar-settings").unwrap().target;
    let request = AgentRequest::new(
        Some(window),
        AgentCommand::Act {
            target,
            action: AgentAction::Accessibility {
                action: A11yAction::Press,
            },
        },
    );
    trace.record_request(driver.app(), &request);
    let press = driver.execute(request);
    assert!(press.ok && press.handled == Some(true), "{press:?}");
    cycles.push(CycleRecord::new(
        driver.app().runtime().now(),
        press.cycle.unwrap(),
    ));
    let reference = driver.repro_reference().unwrap();
    let snapshot = driver.execute(observe()).snapshot.unwrap();
    assert!(node(&snapshot, "settings").is_some());

    Archive {
        app: ENTRY.into(),
        initial,
        trace,
        cycles,
        reference,
    }
}

#[tokio::test]
async fn redacted_workbench_archive_replays_identical_layout_and_pixels() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let mut projection = runtime.reactive().subscribe();
        runtime
            .set_secret(SECRET_NAME, SENTINEL.into())
            .await
            .unwrap();
        timeout(
            UPDATE_TIMEOUT,
            projection.wait_for(|state| state.catalog.secret_names.contains(SECRET_NAME)),
        )
        .await
        .unwrap()
        .unwrap();

        let recorded = record(&runtime);
        let json = serde_json::to_string(&recorded).unwrap();
        assert!(!json.contains(SENTINEL));
        let mut bytes = Vec::new();
        recorded.write(&mut bytes).unwrap();
        let recording = Archive::read(bytes.as_slice()).unwrap();
        assert_eq!(recording, recorded);
        let replay = recording.verify(ENTRY, definition(&runtime)).unwrap();
        assert_eq!((replay.events, replay.cycles, replay.windows), (2, 2, 1));

        // Set to the fixture path when refreshing the archive after a deliberate UI change.
        if let Some(path) = std::env::var_os("OCTOII_CAPTURE_REPRO") {
            fs::write(path, bytes).unwrap();
        } else {
            let fixture = Archive::read(ARCHIVE).unwrap();
            assert_eq!(fixture.reference, recording.reference);
            assert_eq!(fixture.verify(ENTRY, definition(&runtime)).unwrap(), replay);
        }
        runtime.shutdown().await.unwrap();
    })
    .await;
}
