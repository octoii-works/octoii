use octara::prelude::*;
use octara_kit::icons;
use octoii_core::AccessMode;

use crate::design::{
    controls::ActionTone,
    icons::{BadgeTone, PhosphorIcon, badge},
    tokens::{SPACE_6, SPACE_8, SPACE_12, SPACE_16},
};

use super::{
    Context, SettingsAction, card, choice_menu, hint, optional_toggle, protected_request, request,
    row, section, status,
};
use crate::settings::{HostSettings, SshAgentSource, secondary};

#[ui]
pub(super) fn remote(b: &mut BuildCx<'_>, cx: &Context) -> El {
    let relay = optional_toggle(
        b,
        cx,
        "settings-relay-policy-toggle",
        "Allow relays",
        |s| (s.allow_relay, s.capabilities.relay_policy),
        SettingsAction::SetAllowRelay,
    );
    section()
        .child(cx.project(
            |s| (s.hosts.clone(), s.capabilities.add_remote_host),
            |_, (hosts, can_add), cx| {
                let mut rows = match hosts.as_deref() {
                    Some([]) => vec![hint("No remote Hosts are paired.")],
                    Some(hosts) => hosts.iter().map(|host| host_row(cx, host)).collect(),
                    None => vec![hint("Remote Host status is unavailable.")],
                };
                rows.push(row("settings-add-remote-host", "Add Remote Host", Some("Use SSH bootstrap or a pairing invite."),
                    protected_request("settings-add-remote-host-open", "Add Host…", ActionTone::Primary, cx, SettingsAction::AddRemoteHost)
                        .disabled(!*can_add)));
                card("settings-host-list", "Remote Hosts", rows)
            },
        ))
        .child(cx.project(
            |s| (s.capabilities.mobile_pairing, s.capabilities.copy_host_install),
            |_, (pair, setup), cx| card("settings-other-devices", "Use Octoii on Other Devices", [
                hstack().fill_width().wrap(FlexWrap::Wrap).spacing(SPACE_12).padding(Edges::xy(SPACE_16, SPACE_12))
                    .child(device_option("settings-device-pair", "Use on iOS & iPadOS",
                        "Pair with a one-time QR code and verify the code shown on both devices.", icons::DEVICE_MOBILE,
                        protected_request("settings-device-pair-open", "Pair Device…", ActionTone::Subtle, cx, SettingsAction::StartMobilePairing)
                            .disabled(!*pair)))
                    .child(device_option("settings-device-install", "Set up a new Host",
                        "Copy the install command that verifies the release.", icons::DOWNLOAD_SIMPLE,
                        request("settings-device-install-copy", "Copy Command", ActionTone::Subtle, cx, SettingsAction::CopyHostInstall)
                            .disabled(!*setup))),
            ]),
        ))
        .child(card("settings-ssh-and-relay", "SSH & Relay", [
            row("settings-relay-policy", "Allow relays", Some("Use a relay when a direct connection is unavailable."), relay),
            vstack().id("settings-ssh-agent").child(cx.project(
                |s| (s.ssh_agent, s.capabilities.ssh_agent),
                |b, (agent, editable), cx| {
                    let control = match agent {
                        Some(agent) => {
                            let send = cx.clone();
                            choice_menu(b, "settings-ssh-agent-menu", "SSH agent", agent_label(*agent),
                                [SshAgentSource::System, SshAgentSource::Disabled].map(|item| (item, agent_label(item).to_owned())).to_vec(),
                                move |w, agent| send.send(w, SettingsAction::SetSshAgent(agent)),
                            ).disabled(!*editable)
                        }
                        None => status("Unavailable"),
                    };
                    row("settings-ssh-agent-source", "SSH agent", Some("Agent source for SSH bootstrap."), control)
                },
            )),
        ]))
}

fn agent_label(agent: SshAgentSource) -> &'static str {
    match agent {
        SshAgentSource::System => "System agent",
        SshAgentSource::Disabled => "Disabled",
    }
}

#[ui]
fn device_option(id: &str, title: &str, detail: &str, glyph: PhosphorIcon, control: El) -> El {
    vstack()
        .id(id.to_owned())
        .test_id(id.to_owned())
        .grow(1.)
        .basis(165)
        .min_width(140)
        .spacing(SPACE_8)
        .padding(SPACE_12)
        .shape(Shape::Concentric)
        .corner_radius(crate::design::tokens::CARD_RADIUS)
        .background(ColorToken::Elevated)
        .child(
            hstack().align(Align::Center).spacing(SPACE_8).child((
                badge(&format!("{id}-badge"), glyph, BadgeTone::Indigo),
                text(title.to_owned())
                    .font(Font::Subheadline)
                    .text_wrap(TextWrap::Words)
                    .select_none(),
            )),
        )
        .child(secondary(detail.to_owned()))
        .child(control.align_self(AlignItems::Start))
}

#[ui]
fn host_row(cx: &Context, host: &HostSettings) -> El {
    let profile = &host.profile;
    let id = format!("settings-host-{}", profile.host_id);
    let platform = format!(
        "{} · {} · {}",
        profile.os,
        profile.arch,
        if profile.online { "Online" } else { "Offline" }
    );
    let buttons = hstack().spacing(SPACE_6).child((
        protected_request(
            &format!("{id}-upgrade"),
            "Upgrade…",
            ActionTone::Subtle,
            cx,
            SettingsAction::UpgradeHost(profile.host_id),
        )
        .label(format!("Upgrade {}", profile.name))
        .disabled(!host.can_upgrade),
        protected_request(
            &format!("{id}-revoke"),
            "Revoke…",
            ActionTone::Danger,
            cx,
            SettingsAction::RevokeHost(profile.host_id),
        )
        .label(format!("Revoke {}", profile.name))
        .disabled(!host.can_revoke),
    ));
    vstack()
        .child(row(&id, &profile.name, Some(&platform), buttons))
        .child(
            (!profile.tags.is_empty() || host.connectivity.is_some()).then(|| {
                hstack()
                    .padding(Edges::from(
                        [0, SPACE_16, SPACE_8, SPACE_16].map(|x| Some(Length::Px(x as f32))),
                    ))
                    .spacing(SPACE_6)
                    .wrap(FlexWrap::Wrap)
                    .align(Align::Center)
                    .children(profile.tags.iter().map(|tag| {
                        secondary(tag.clone())
                            .padding(Edges::xy(6, 2))
                            .shape(Shape::Capsule)
                            .background(ColorToken::Elevated)
                    }))
                    .child(host.connectivity.clone().map(secondary))
            }),
        )
}

#[ui]
pub(super) fn security(b: &mut BuildCx<'_>, cx: &Context) -> El {
    let biometrics = optional_toggle(
        b,
        cx,
        "settings-biometrics-toggle",
        "Require biometrics",
        |s| {
            (
                s.preferences
                    .as_ref()
                    .map(|p| p.security.require_biometrics),
                s.capabilities.edit_preferences,
            )
        },
        SettingsAction::SetBiometrics,
    );
    section()
        .child(card("settings-approval-auth", "Approval Auth", [
            row("settings-explicit-confirmation", "Explicit confirmation", Some("Confirm a reviewed request by click or Command-Return."),
                crate::design::controls::keycap("settings-approval-shortcut", "⌘↩")),
            row("settings-biometrics", "Require biometrics", Some("Verify with Touch ID or supported device biometrics."), biometrics),
        ]))
        .child(cx.project(
            |s| s.hosts.clone(),
            |b, hosts, cx| {
                let mut rows = Vec::new();
                if let Some(hosts) = hosts {
                    for host in hosts {
                        for grant in &host.ceilings {
                            let peer = host.profile.host_id;
                            let workspace = grant.workspace;
                            let id = format!("settings-ceiling-{peer}-{workspace}");
                            let active = access_label(grant.ceiling);
                            let control = if grant.editable {
                                let send = cx.clone();
                                choice_menu(b, &format!("{id}-menu"), "Workspace access ceiling", active,
                                    [AccessMode::ReadOnly, AccessMode::Ask, AccessMode::Auto, AccessMode::Full]
                                        .map(|mode| (mode, access_label(mode).to_owned())).to_vec(),
                                    move |w, mode| send.send(w, SettingsAction::SetHostCeiling(peer, workspace, mode)))
                            } else {
                                status(active)
                            };
                            rows.push(row(&id, &host.profile.name, Some(&grant.label), control));
                        }
                    }
                }
                if rows.is_empty() {
                    rows.push(hint(if hosts.is_some() { "No paired Host workspace grants are available." } else { "Workspace grants are unavailable." }));
                }
                card("settings-host-ceilings", "Host Ceilings", rows)
            },
        ))
        .child(card("settings-hard-invariants", "Hard Invariants", [
            hint("Peer changes and script changes require human review. A script or shortcut has no approval authority."),
            hint("Space and Return alone cannot approve a protected operation."),
            hint("Native web content and sensitive views require authorization for capture."),
        ]))
}

fn access_label(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::ReadOnly => "Plan",
        AccessMode::Ask => "Ask",
        AccessMode::Auto => "Auto",
        AccessMode::Full => "Full",
    }
}
