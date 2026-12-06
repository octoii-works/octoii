//! Offline captures of the native Settings window.

use octara::prelude::*;
use octoii_client::rpc::PROTOCOL;
use octoii_core::{AccessMode, HostId, HostProfile};
use octoii_ui::{
    approval::{HostSecuritySurface, security_sheet},
    design::{
        appearance::{ClientAppearancePrefs, ImportedTheme, PaneMaterial},
        controls::{ActionTone, action_button},
        theme::window_canvas,
    },
    settings::{
        DaemonSettings, DaemonState, HostSettings, PairingCard, SettingsAction,
        SettingsCapabilities, SettingsPage, SettingsSnapshot, SettingsState, SshAgentSource,
        mount_settings,
    },
};

const SETTINGS_TITLE: &str = "Octoii Settings";
const SAMPLE_PAIRING_MESSAGE: &str = "Octoii pairing demo. This sample cannot enroll a device.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SettingsScene {
    Interface,
    Themes,
    RemoteHosts,
    Daemon,
    Pairing,
}

impl SettingsScene {
    const fn page(self) -> SettingsPage {
        match self {
            Self::Interface => SettingsPage::Interface,
            Self::Themes => SettingsPage::Themes,
            Self::RemoteHosts | Self::Pairing => SettingsPage::RemoteHosts,
            Self::Daemon => SettingsPage::Daemon,
        }
    }
}

pub(super) fn application(scene: SettingsScene, scheme: ColorScheme) -> AppDefinition {
    let snapshot = sample_snapshot(scheme);
    let options = WindowOptions {
        titlebar: TitlebarStyle::HiddenInset {
            traffic_light_offset: None,
        },
        min_size: Some(Size::new(680., 500.)),
        viewport: WindowViewport::new(Size::new(1060., 780.), 1.),
        presentation: snapshot.appearance.presentation(scheme, SETTINGS_TITLE),
        ..WindowOptions::default()
    };
    AppDefinition::new().window(WindowDefinition::new(options, move |b| {
        settings_window(b, scene, scheme, snapshot.clone())
    }))
}

#[ui]
fn settings_window(
    b: &mut BuildCx<'_>,
    scene: SettingsScene,
    scheme: ColorScheme,
    snapshot: SettingsSnapshot,
) -> El {
    let state = SettingsState::new(b, scene.page(), snapshot);
    let security = b.signal((scene == SettingsScene::Pairing).then(sample_pairing_sheet));
    let view = mount_settings(b, state.route, state.snapshot, move |w, action| {
        if w.with(security, Option::is_some) {
            return;
        }
        match action {
            SettingsAction::Appearance(appearance) => {
                w.set_window_presentation(appearance.presentation(scheme, SETTINGS_TITLE));
                w.update(state.snapshot, |s| s.appearance = *appearance);
            }
            SettingsAction::StartMobilePairing => {
                w.set(security, Some(sample_pairing_sheet()));
            }
            SettingsAction::SetAllowRelay(allow) => {
                w.update(state.snapshot, |s| s.allow_relay = Some(allow));
            }
            SettingsAction::SetSshAgent(agent) => {
                w.update(state.snapshot, |s| s.ssh_agent = Some(agent));
            }
            _ => w.update(state.snapshot, |s| {
                s.notice = Some("This action is unavailable in the offline demo.".into());
            }),
        }
    });
    security_sheet(view.background(window_canvas()), b, security)
}

fn sample_pairing_sheet() -> HostSecuritySurface {
    // This plain text is outside the pairing protocol. No invitation, endpoint,
    // key material, or real verification code enters the capture app.
    let card = PairingCard::from_payload(SAMPLE_PAIRING_MESSAGE, Some("482615"), u64::MAX)
        .expect("the fixed sample pairing message fits a QR code");
    HostSecuritySurface::new(move |_| {
        vstack().spacing(12).child((
            text("Device pairing")
                .font(Font::Headline)
                .semantic_role(SemanticRole::Heading)
                .select_none(),
            text("Offline sample. Scanning displays a message and cannot enroll a device.")
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary)
                .text_wrap(TextWrap::Words)
                .select_none(),
            card.view(),
            action_button(
                "settings-demo-pairing-done",
                "Done",
                ActionTone::Subtle,
                |w| {
                    if let Some(close) = w.close_handle() {
                        close.close(w);
                    }
                },
            ),
        ))
    })
}

fn sample_snapshot(scheme: ColorScheme) -> SettingsSnapshot {
    SettingsSnapshot {
        appearance: ClientAppearancePrefs {
            pane_material: PaneMaterial::Glass,
            imported_light: Some(ImportedTheme {
                name: "Paper Birch".into(),
                background: 0xf8f4e9,
                foreground: 0x302d2b,
                selection: Some(0xddd4bd),
                palette: [
                    0x37312e, 0xa34145, 0x516b42, 0x8a611c, 0x426b9c, 0x865a86, 0x3a7273, 0xe7dfcf,
                    0x716860, 0xb84b50, 0x648251, 0x997023, 0x517fae, 0x996c99, 0x478788, 0xfbf7ee,
                ],
            }),
            imported_dark: Some(ImportedTheme {
                name: "Deep Harbor".into(),
                background: 0x14232c,
                foreground: 0xe2edf1,
                selection: Some(0x354e62),
                palette: [
                    0x1d3441, 0xe57b86, 0x8ac49d, 0xe1be7b, 0x82aee3, 0xbd99d6, 0x7bc8c6, 0xcde5df,
                    0x546d7d, 0xf4979f, 0xa5d7b5, 0xf3d59c, 0xa5c9f4, 0xd1b7ea, 0xa0e1df, 0xf2f8fb,
                ],
            }),
            ..ClientAppearancePrefs::default()
        },
        daemon: DaemonSettings {
            state: DaemonState::Running,
            version: Some(env!("CARGO_PKG_VERSION").into()),
            uptime_secs: Some(6 * 3600 + 42 * 60),
            active_procs: Some(4),
            protocol: Some(PROTOCOL.into()),
            listener: Some("X25519MLKEM768 · Listening".into()),
            lan: Some("mDNS active".into()),
            tailnet: Some("Bound".into()),
        },
        capabilities: SettingsCapabilities {
            daemon_lifecycle: true,
            add_remote_host: true,
            mobile_pairing: true,
            copy_host_install: true,
            relay_policy: true,
            ssh_agent: true,
            import_theme: true,
            ..SettingsCapabilities::default()
        },
        hosts: Some(sample_hosts()),
        allow_relay: Some(false),
        ssh_agent: Some(SshAgentSource::System),
        system_scheme: Some(scheme),
        ..SettingsSnapshot::default()
    }
}

fn sample_hosts() -> Vec<HostSettings> {
    const SAMPLE_PUBLICATION_MS: u64 = 1_796_500_800_000;
    vec![
        HostSettings {
            profile: HostProfile {
                host_id: HostId([1; 32]),
                name: "build-station".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                tags: ["24x7", "gpu", "chromium"].map(String::from).to_vec(),
                repos: Vec::new(),
                online: true,
                ceiling: AccessMode::Ask,
                updated_at_ms: SAMPLE_PUBLICATION_MS,
            },
            ceilings: Vec::new(),
            connectivity: Some("Direct · 12 ms".into()),
            can_upgrade: true,
            can_revoke: true,
        },
        HostSettings {
            profile: HostProfile {
                host_id: HostId([2; 32]),
                name: "studio-mini".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                tags: vec!["chromium".into()],
                repos: Vec::new(),
                online: false,
                ceiling: AccessMode::ReadOnly,
                updated_at_ms: SAMPLE_PUBLICATION_MS,
            },
            ceilings: Vec::new(),
            connectivity: None,
            can_upgrade: false,
            can_revoke: true,
        },
    ]
}
