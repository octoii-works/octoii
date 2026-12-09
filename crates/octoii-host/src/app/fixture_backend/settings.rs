use std::collections::BTreeMap;

use octoii_core::{HostId, Preferences};
use octoii_protocol::{
    peer::{PeerChange, PeerReply, PeerStep},
    settings::{
        ModelProfile, OperatorReview, PeerPath, PeerRoute, PeerSettings, ProviderSettings,
        SettingsReply, SettingsRequest, SettingsStatus, review_digest,
    },
    synced_home::{SyncedHomeEntry, SyncedHomeFile, SyncedHomeReply, SyncedHomeRequest},
};

use crate::{HostError, Result};

use super::Data;

#[derive(Default)]
pub(super) struct FixtureSettings {
    pub(super) label: Option<String>,
    pub(super) preferences: Preferences,
    pub(super) models: Vec<ModelProfile>,
    pub(super) providers: Vec<ProviderSettings>,
    pub(super) files: BTreeMap<String, (SyncedHomeEntry, Option<String>)>,
    review: Option<(OperatorReview, PeerChange)>,
}

impl Data {
    pub(super) fn setting_request(&mut self, request: SettingsRequest) -> Result<SettingsReply> {
        let host = self.view.local_host.ok_or(HostError::Disconnected)?;
        if !request.is_projection() {
            self.require_live()?;
        }
        match request {
            SettingsRequest::Status => {
                let peers = self
                    .view
                    .hosts
                    .values()
                    .filter(|profile| profile.host_id != host)
                    .map(|profile| PeerSettings {
                        profile: profile.clone(),
                        ceilings: vec![],
                        upgrade_available: false,
                        path: Some(PeerPath {
                            route: PeerRoute::Direct,
                            rtt_ms: 19,
                        }),
                    })
                    .collect();
                Ok(SettingsReply::Status(SettingsStatus {
                    version: "fixture".into(),
                    uptime_secs: self.milliseconds / 1000,
                    active_procs: self
                        .view
                        .procs
                        .values()
                        .filter(|row| super::super::overview::running(&row.state))
                        .count() as u32,
                    can_write: self.require_live().is_ok(),
                    client_label: self.settings.label.clone(),
                    can_edit_client_label: true,
                    mesh: None,
                    peers: Some(peers),
                    providers: self.settings.providers.clone(),
                    models: self.settings.models.clone(),
                    profiles: Some(vec!["Default".into()]),
                }))
            }
            SettingsRequest::SetPreference(change) => {
                let mut preferences = self.settings.preferences.clone();
                change.apply(&mut preferences);
                preferences
                    .validate()
                    .map_err(|_| HostError::InvalidReply)?;
                self.settings.preferences = preferences.clone();
                Ok(SettingsReply::Preferences(preferences))
            }
            SettingsRequest::ReviewPeer(change) => {
                let mut id = [0; 32];
                id[..16].copy_from_slice(&self.allocate());
                let text = "Review the fixture peer change".to_owned();
                let review = OperatorReview {
                    id,
                    digest: review_digest(host, &id, &text),
                    text,
                };
                self.settings.review = Some((review.clone(), change));
                Ok(SettingsReply::Review(review))
            }
            SettingsRequest::DecidePeer {
                id,
                digest,
                approved,
            } => {
                if self
                    .settings
                    .review
                    .as_ref()
                    .is_none_or(|(review, _)| review.id != id || review.digest != digest)
                {
                    return Err(HostError::InvalidReply);
                }
                let (_, change) = self.settings.review.take().expect("review was validated");
                let reply = if approved && matches!(change, PeerChange::Invite { .. }) {
                    PeerReply::Exchange {
                        step: PeerStep::ShareInvite,
                        peer: None,
                        token: Some("fixture-invitation".into()),
                        sas: Some("418205".into()),
                    }
                } else {
                    PeerReply::Ack
                };
                Ok(SettingsReply::Peer {
                    reply,
                    expires_at_ms: approved.then_some(self.milliseconds + 60_000),
                })
            }
            SettingsRequest::SetClientLabel(label) => {
                self.settings.label = Some(label);
                Ok(SettingsReply::Ack)
            }
            SettingsRequest::StoreProviderKey { provider, key } => {
                let provider = self
                    .settings
                    .providers
                    .iter_mut()
                    .find(|row| row.id == provider)
                    .ok_or(HostError::InvalidReply)?;
                provider.key_configured = Some(!key.0.is_empty());
                Ok(SettingsReply::Ack)
            }
            SettingsRequest::CheckProvider { provider } => {
                if self.settings.providers.iter().any(|row| row.id == provider) {
                    Ok(SettingsReply::ProviderReachable)
                } else {
                    Err(HostError::InvalidReply)
                }
            }
            SettingsRequest::EditSchedule { .. } => Err(HostError::Unsupported),
        }
    }
}

impl FixtureSettings {
    pub(super) fn synced_home(
        &mut self,
        request: SyncedHomeRequest,
        host: HostId,
        now: u64,
    ) -> Result<SyncedHomeReply> {
        let (path, expected_rev, content) = match request {
            SyncedHomeRequest::List { prefix } => {
                let prefix = prefix.as_deref().map(|prefix| prefix.trim_end_matches('/'));
                if prefix.is_some_and(|prefix| !valid_path(prefix)) {
                    return Err(HostError::InvalidReply);
                }
                return Ok(SyncedHomeReply::Entries(
                    self.files
                        .values()
                        .filter(|(entry, content)| {
                            content.is_some()
                                && prefix.is_none_or(|prefix| {
                                    entry.path == prefix
                                        || entry
                                            .path
                                            .strip_prefix(prefix)
                                            .is_some_and(|tail| tail.starts_with('/'))
                                })
                        })
                        .map(|(entry, _)| entry.clone())
                        .collect(),
                ));
            }
            SyncedHomeRequest::Read { path } => {
                return self
                    .files
                    .get(&path)
                    .and_then(|(entry, content)| {
                        content.as_ref().map(|content| {
                            SyncedHomeReply::File(SyncedHomeFile {
                                entry: entry.clone(),
                                content: content.clone(),
                            })
                        })
                    })
                    .ok_or(HostError::InvalidReply);
            }
            SyncedHomeRequest::Write {
                path,
                content,
                expected_rev,
            } => (path, expected_rev, Some(content)),
            SyncedHomeRequest::Delete { path, expected_rev } => (path, Some(expected_rev), None),
        };
        let current = self.files.get(&path);
        let size = content.as_ref().map_or(0, String::len);
        if !valid_path(&path)
            || content.as_ref().is_some_and(|content| {
                size > 256 * 1024
                    || content.bytes().any(|byte| {
                        byte.is_ascii_control() && !matches!(byte, b'\t' | b'\r' | b'\n')
                    })
            })
            || current.and_then(|(entry, content)| content.as_ref().map(|_| entry.rev))
                != expected_rev
        {
            return Err(HostError::InvalidReply);
        }
        let others = self.files.iter().filter(|(other, _)| *other != &path);
        let total: usize = others
            .filter_map(|(_, (_, content))| content.as_ref().map(String::len))
            .sum();
        if total + size > 32 * 1024 * 1024 {
            return Err(HostError::InvalidReply);
        }
        let entry = SyncedHomeEntry {
            rev: current.map_or(1, |(row, _)| row.rev + 1),
            updated_at_ms: now,
            updated_by: host,
            size_bytes: size as u32,
            is_conflict: path
                .rsplit('/')
                .next()
                .is_some_and(|name| name.contains(".conflict-")),
            path: path.clone(),
        };
        let reply = if content.is_some() {
            SyncedHomeReply::Written(entry.clone())
        } else {
            SyncedHomeReply::Deleted
        };
        self.files.insert(path, (entry, content));
        Ok(reply)
    }
}

fn valid_path(path: &str) -> bool {
    path.len() <= 1024
        && path.split('/').all(|component| {
            let name = component.to_ascii_lowercase();
            !matches!(name.as_str(), "" | "." | ".." | ".env" | ".ds_store")
                && !name.contains(['\0', '\\'])
                && !name.starts_with(".env.")
                && ![".tmp", ".swp", "~", ".key", ".pem"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        })
}
