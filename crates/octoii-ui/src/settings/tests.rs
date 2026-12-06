use std::{cell::RefCell, rc::Rc};

use octara::{
    model::input::{InteractionEvent, Key, KeyEvent, Modifiers},
    runtime::Input,
};
use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

use super::*;

struct Fixture {
    driver: HeadlessDriver,
    state: SettingsState,
    window: WindowId,
    actions: Rc<RefCell<Vec<SettingsAction>>>,
}

impl Fixture {
    fn launch(page: SettingsPage, snapshot: SettingsSnapshot) -> Self {
        Self::with_height(page, snapshot, 500.)
    }

    fn with_height(page: SettingsPage, snapshot: SettingsSnapshot, height: f32) -> Self {
        let mut driver = HeadlessDriver::default();
        let slot = Rc::new(std::cell::Cell::new(None));
        let state_slot = slot.clone();
        let actions = Rc::new(RefCell::new(Vec::new()));
        let log = actions.clone();
        let scheme = snapshot.system_scheme.unwrap_or(ColorScheme::Light);
        let theme = snapshot.appearance.appearance(scheme);
        let windows = driver
            .launch(AppDefinition::new().window(WindowDefinition::new(
                WindowOptions {
                    presentation: WindowPresentation {
                        theme,
                        ..WindowPresentation::default()
                    },
                    viewport: WindowViewport {
                        size: Size::new(680., height),
                        ..WindowViewport::default()
                    },
                    ..WindowOptions::default()
                },
                move |b| {
                    let state = SettingsState::new(b, page, snapshot.clone());
                    state_slot.set(Some(state));
                    let log = log.clone();
                    mount_settings(b, state.route, state.snapshot, move |w, action| {
                        if let SettingsAction::Appearance(prefs) = &action {
                            w.update(state.snapshot, |snapshot| {
                                snapshot.appearance = (**prefs).clone()
                            });
                        }
                        log.borrow_mut().push(action);
                    })
                },
            )))
            .unwrap();
        Self {
            driver,
            window: windows[0],
            state: slot.get().unwrap(),
            actions,
        }
    }

    fn act(&mut self, id: &str, action: SemanticAction) {
        let tree = self
            .driver
            .app()
            .runtime()
            .window(self.window)
            .unwrap()
            .tree();
        let nodes = tree.test_ids(id);
        assert_eq!(nodes.len(), 1, "expected unique node {id}");
        let target = tree.guard(nodes[0]);
        let receipt = self.driver.execute(AgentRequest::new(
            Some(self.window),
            AgentCommand::Act {
                target,
                action: AgentAction::Semantic { action },
            },
        ));
        assert!(receipt.ok, "{id}: {receipt:?}");
    }

    fn activate(&mut self, id: &str) {
        self.act(id, SemanticAction::Activate);
    }

    fn route(&mut self, page: SettingsPage) {
        self.driver
            .app_mut()
            .update_window(self.window, |w| w.set(self.state.route, page))
            .unwrap();
        self.on_page(page);
    }

    fn on_page(&self, page: SettingsPage) {
        let tree = self
            .driver
            .app()
            .runtime()
            .window(self.window)
            .unwrap()
            .tree();
        let heading = tree.test_ids("settings-page-title")[0];
        assert_eq!(tree.text(heading).unwrap().text.as_ref(), page.title());
    }
}

#[test]
fn all_pages_can_be_routed_and_search_reveals_an_exact_setting() {
    let mut fixture =
        Fixture::with_height(SettingsPage::General, SettingsSnapshot::default(), 300.);
    for page in SettingsPage::ALL {
        fixture.route(page);
    }
    fixture.route(SettingsPage::General);
    fixture.act(
        "settings-search-input",
        SemanticAction::SetText("termnal scrolback".into()),
    );
    fixture.activate("settings-search-result-settings-scrollback");
    fixture.on_page(SettingsPage::Terminal);
    let tree = fixture
        .driver
        .app()
        .runtime()
        .window(fixture.window)
        .unwrap()
        .tree();
    assert_eq!(tree.named_nodes("settings-scrollback").len(), 1);
    let [scroll] = tree.test_ids(CONTENT) else {
        panic!("missing settings scrollport")
    };
    assert!(
        tree.scroll(*scroll).unwrap().offset.y > 0.,
        "search did not reveal a row below the fold"
    );

    fixture.activate("settings-back");
    fixture.on_page(SettingsPage::General);
    fixture.activate("settings-forward");
    fixture.on_page(SettingsPage::Terminal);
    let tree = fixture
        .driver
        .app()
        .runtime()
        .window(fixture.window)
        .unwrap()
        .tree();
    assert_eq!(tree.scroll(tree.test_ids(CONTENT)[0]).unwrap().offset.y, 0.);
    fixture
        .driver
        .app_mut()
        .update_window(fixture.window, |w| w.focus("settings-search-input"))
        .unwrap();
    fixture.act(
        "settings-search-input",
        SemanticAction::SetText("biometrics".into()),
    );
    fixture
        .driver
        .dispatch(
            fixture.window,
            Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                Key::Enter,
                Modifiers::empty(),
            ))),
        )
        .unwrap();
    fixture.on_page(SettingsPage::Security);
}

#[test]
fn client_preferences_are_sent_with_the_current_snapshot_and_protected_keys_are_ignored() {
    let snapshot = SettingsSnapshot {
        daemon: DaemonSettings {
            state: DaemonState::Running,
            ..DaemonSettings::default()
        },
        capabilities: SettingsCapabilities {
            daemon_lifecycle: true,
            ..SettingsCapabilities::default()
        },
        ..SettingsSnapshot::default()
    };
    let mut fixture = Fixture::launch(SettingsPage::Interface, snapshot);
    fixture.activate("settings-color-scheme-2");
    fixture.activate("settings-toolbar-layout-options-option-2");
    let actions = fixture.actions.borrow();
    let [
        SettingsAction::Appearance(first),
        SettingsAction::Appearance(second),
    ] = actions.as_slice()
    else {
        panic!("unexpected appearance actions");
    };
    use crate::design::appearance::{ColorSchemePref, ToolbarLayout};
    assert_eq!(first.color_scheme, ColorSchemePref::Dark);
    assert_eq!(second.color_scheme, ColorSchemePref::Dark);
    assert_eq!(second.toolbar_layout, ToolbarLayout::Right);
    drop(actions);

    fixture.route(SettingsPage::Daemon);
    fixture
        .driver
        .app_mut()
        .update_window(fixture.window, |w| w.focus("settings-daemon-stop"))
        .unwrap();
    for key in [Key::Space, Key::Enter] {
        fixture
            .driver
            .dispatch(
                fixture.window,
                Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                    key,
                    Modifiers::empty(),
                ))),
            )
            .unwrap();
    }
    assert_eq!(fixture.actions.borrow().len(), 2);
    fixture.activate("settings-daemon-stop");
    assert_eq!(
        fixture.actions.borrow().last(),
        Some(&SettingsAction::StopDaemon)
    );
}

#[test]
fn pairing_secrets_are_excluded_from_untrusted_observation() {
    assert_eq!(
        PairingCard::from_payload("octoii://pair/test", Some("12 34"), 25).err(),
        Some(PairingCardError::InvalidCode)
    );
    let card = PairingCard::from_payload("octoii://pair/test", Some("034572"), 25).unwrap();
    assert!(PairingCard::from_payload(&"deadbeef".repeat(425), None, 25).is_ok());
    assert!(!card.is_expired(24));
    assert!(card.is_expired(25));

    let mut driver = HeadlessDriver::default();
    let [window] = driver
        .launch(
            AppDefinition::new()
                .window(WindowDefinition::new(WindowOptions::default(), move |_| {
                    card.view()
                })),
        )
        .unwrap()[..]
    else {
        panic!("missing settings window")
    };
    let receipt = driver.execute(AgentRequest::new(Some(window), AgentCommand::Observe));
    assert!(receipt.ok);
    let public_tree = serde_json::to_string(&receipt).unwrap();
    assert!(!public_tree.contains("octoii://pair/test"));
    assert!(!public_tree.contains("034 572"));
    assert!(!public_tree.contains("settings-pairing-qr"));
}

#[test]
fn settings_pages_pass_headless_layout_audit_at_minimum_size() {
    for scheme in [ColorScheme::Light, ColorScheme::Dark] {
        let snapshot = SettingsSnapshot {
            system_scheme: Some(scheme),
            ..SettingsSnapshot::default()
        };
        let mut fixture = Fixture::launch(SettingsPage::Daemon, snapshot);
        for page in SettingsPage::ALL {
            fixture.route(page);
            let receipt = fixture
                .driver
                .execute(AgentRequest::new(Some(fixture.window), AgentCommand::Audit));
            assert!(
                receipt.ok && receipt.findings.as_ref().is_some_and(Vec::is_empty),
                "{scheme:?} {page}: {:?}",
                receipt.findings
            );
        }
    }
}

#[test]
fn host_ceiling_choices_and_memory_reads_keep_their_workspace_scope() {
    use octoii_core::{
        AccessMode, HostId, HostProfile, WorkspaceId,
        memory::{MemoryScope, MemorySummary, NoteAuthor},
    };

    let host = HostId([1; 32]);
    let workspace = WorkspaceId([2; 16]);
    let scope = MemoryScope::Workspace(workspace);
    let note = MemorySummary {
        id: "shared".into(),
        scope,
        pinned: false,
        title: "Deployment origin".into(),
        tags: Vec::new(),
        updated_by: NoteAuthor::Human,
        updated_at_ms: 1,
        last_hit_at_ms: 0,
        archived_at_ms: None,
    };
    let snapshot = SettingsSnapshot {
        hosts: Some(vec![HostSettings {
            profile: HostProfile {
                host_id: host,
                name: "example-host".into(),
                os: "linux".into(),
                arch: "aarch64".into(),
                tags: vec!["24x7".into()],
                repos: Vec::new(),
                online: true,
                ceiling: AccessMode::Ask,
                updated_at_ms: 1,
            },
            ceilings: vec![HostCeiling {
                workspace,
                label: "Workspace".into(),
                ceiling: AccessMode::Ask,
                editable: true,
            }],
            connectivity: None,
            can_upgrade: false,
            can_revoke: true,
        }]),
        memory: Some(vec![
            MemorySummary {
                scope: MemoryScope::Global,
                ..note.clone()
            },
            note,
        ]),
        ..SettingsSnapshot::default()
    };
    let mut fixture = Fixture::launch(SettingsPage::Security, snapshot);
    let menu = format!("settings-ceiling-{host}-{workspace}-menu");
    fixture.activate(&menu);
    fixture.activate(&format!("{menu}-2"));
    fixture.route(SettingsPage::Memory);
    fixture.activate(&format!(
        "settings-memory-workspace-{workspace}-shared-open"
    ));
    assert_eq!(
        fixture.actions.borrow().as_slice(),
        &[
            SettingsAction::SetHostCeiling(host, workspace, AccessMode::Auto),
            SettingsAction::OpenMemory(scope, "shared".into()),
        ]
    );
}
