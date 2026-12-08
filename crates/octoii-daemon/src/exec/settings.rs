use std::collections::BTreeSet;

use octoii_runtime::{
    BUILTIN_PROVIDERS, builtin_environment_configured, builtin_provider, check_builtin_provider,
};
use {
    octoii_core::memory::MemoryScope,
    octoii_core::schedule::ScheduleRequest,
    octoii_protocol::settings::{
        ModelProfile, PeerSettings, ProviderSettings, ScheduleEdit, ScriptGeneration,
        SettingsReply, SettingsRequest, SettingsStatus,
    },
};

use super::{
    BuiltinModel, CallerPrincipal, ExecContext, GateError, ProcManager, Result, SyscallReply,
    WorkspaceRegistration, host_error,
};

impl ProcManager {
    pub(super) async fn settings(
        &self,
        principal: &CallerPrincipal,
        request: SettingsRequest,
    ) -> Result<SyscallReply> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let reply = match request {
            SettingsRequest::EditSchedule { expected, edit } => {
                let session = expected.session;
                let id = expected.id;
                let request = match edit {
                    ScheduleEdit::SetEnabled(enabled) => ScheduleRequest::SetEnabled {
                        session,
                        id,
                        enabled,
                    },
                    ScheduleEdit::Run => ScheduleRequest::Run { session, id },
                };
                return super::schedule::dispatch(
                    self.state.clone(),
                    principal.clone(),
                    request,
                    self.now(),
                    Some(*expected),
                )
                .await;
            }
            SettingsRequest::Status => {
                let workspaces: Vec<_> = self.kernel.workspaces().collect();
                let peers = self.peer_settings().await?;
                let mut state = ExecContext::clone(&self.state);
                let status = state
                    .settings_status(self.now().saturating_sub(self.started_ms) / 1_000, peers)
                    .await?;
                state.check_settings_workspaces(&workspaces)?;
                SettingsReply::Status(status)
            }
            SettingsRequest::Memory => {
                let mut state = ExecContext::clone(&self.state);
                let (scopes, workspaces) = state.settings_memory_scopes().await?;
                let notes = self.store.list_memory(&scopes, true).await?;
                state.check_settings_workspaces(&workspaces)?;
                SettingsReply::Memory(notes)
            }
            SettingsRequest::SetPreference(change) => {
                let state = ExecContext::clone(&self.state);
                state.ensure_writer()?;
                let preferences = self.store.change_preference(change).await?;
                state.ensure_writer()?;
                SettingsReply::Preferences(preferences)
            }
            SettingsRequest::StoreProviderKey { provider, key } => {
                if !builtin_provider(&provider).is_some_and(|(_, needs_key, _)| needs_key)
                    || !(1..=4096).contains(&key.0.len())
                    || !key.0.bytes().all(|byte| byte.is_ascii_graphic())
                {
                    return Err(
                        GateError::InvalidRequest("invalid provider or API key".into()).into(),
                    );
                }
                let state = ExecContext::clone(&self.state);
                state.ensure_writer()?;
                self.store.set_provider_key(&provider, key).await?;
                state.ensure_writer()?;
                SettingsReply::Ack
            }
            SettingsRequest::ArchiveExpiredMemory => {
                let mut state = ExecContext::clone(&self.state);
                state.ensure_writer()?;
                let (scopes, workspaces) = state.settings_memory_scopes().await?;
                state.ensure_writer()?;
                let archived = self
                    .store
                    .archive_unused_memory(&scopes, self.now())
                    .await?;
                state.check_settings_workspaces(&workspaces)?;
                state.ensure_writer()?;
                SettingsReply::ArchivedMemory(archived)
            }
            SettingsRequest::SetClientLabel(label) => {
                self.set_local_host_label(label).await?;
                SettingsReply::Ack
            }
            SettingsRequest::ReviewPeer(change) => {
                self.review_settings_peer(principal, change).await?
            }
            SettingsRequest::DecidePeer {
                id,
                digest,
                approved,
            } => self.decide_settings_peer(id, digest, approved).await?,
            SettingsRequest::CheckProvider { provider } => {
                let key = if matches!(provider.as_str(), "openai" | "anthropic") {
                    self.store.provider_key(&provider).await?
                } else {
                    None
                };
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    check_builtin_provider(&provider, key),
                )
                .await
                .map_err(host_error)?
                .map_err(host_error)?;
                SettingsReply::ProviderReachable
            }
        };
        Ok(SyscallReply::Settings(Box::new(reply)))
    }
}

impl ProcManager {
    async fn peer_settings(&self) -> Result<Option<Vec<PeerSettings>>> {
        let Ok(profiles) = self.host_profiles().await else {
            return Ok(None);
        };
        let (local, workspaces, grants, profile_root, mut paths) = {
            let state = self.state.clone();
            (
                state.kernel.host(),
                state.kernel.workspaces().collect::<Vec<_>>(),
                state.peer_grants.clone(),
                state.profile_root.clone(),
                state
                    .mesh_endpoint
                    .get()
                    .map_or_else(Default::default, |endpoint| endpoint.settings_routes()),
            )
        };
        let projected_workspaces = workspaces.clone();
        let peers = tokio::task::spawn_blocking(move || -> Result<Option<Vec<PeerSettings>>> {
            let mut peers = Vec::new();
            for profile in profiles
                .into_iter()
                .filter(|profile| profile.host_id != local)
            {
                let mut ceilings = Vec::new();
                if let Some(verified) = grants.load(profile.host_id).map_err(host_error)? {
                    for workspace in &workspaces {
                        if let Some(grant) = verified
                            .grant(workspace.id)
                            .filter(|grant| grant.generation == workspace.generation)
                        {
                            let name = workspace.root.file_name().map_or_else(
                                || workspace.id.to_string(),
                                |name| name.to_string_lossy().into_owned(),
                            );
                            ceilings.push((workspace.id, name, grant.ceiling));
                        }
                    }
                }
                let upgrade_available =
                    profile.online && super::upgrade::peer_release(&profile_root, &profile).is_ok();
                let path = paths.remove(&profile.host_id);
                peers.push(PeerSettings {
                    profile,
                    ceilings,
                    upgrade_available,
                    path,
                });
            }
            Ok(Some(peers))
        })
        .await
        .map_err(host_error)??;
        if !self.kernel.workspaces().eq(projected_workspaces) {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(peers)
    }
}

impl ExecContext {
    async fn settings_status(
        &mut self,
        uptime_secs: u64,
        peers: Option<Vec<PeerSettings>>,
    ) -> Result<SettingsStatus> {
        let local = self.kernel.host();
        let store = self.store.clone();
        let profile_providers = store.provider_key_status(BUILTIN_PROVIDERS).await.ok();
        let mut providers: Vec<_> = BUILTIN_PROVIDERS
            .iter()
            .enumerate()
            .filter_map(|(index, &id)| {
                let (name, needs_key, can_check) = builtin_provider(id)?;
                let key_configured = needs_key
                    .then(|| {
                        if builtin_environment_configured(id) {
                            Some(true)
                        } else {
                            profile_providers.as_ref().map(|providers| providers[index])
                        }
                    })
                    .flatten();
                Some(ProviderSettings {
                    id: id.into(),
                    label: name.into(),
                    detail: if needs_key {
                        "Builtin API key"
                    } else {
                        "Local model server"
                    }
                    .into(),
                    key_configured,
                    can_check: can_check && (!needs_key || key_configured == Some(true)),
                })
            })
            .collect();
        let profile_root = self.profile_root.clone();
        let (registered_providers, profiles) = tokio::task::spawn_blocking(move || {
            let providers = super::drivers::settings_providers(&profile_root);
            let profiles = super::drivers::profiles::list(&profile_root)
                .ok()
                .map(|rows| rows.into_iter().map(|profile| profile.name).collect());
            (providers, profiles)
        })
        .await
        .map_err(host_error)?;
        providers.extend(registered_providers);
        let models = self
            .models
            .as_ref()
            .map_or_else(octoii_ai::catalogue::bundled, |(models, _)| models.models());
        let models = models
            .into_iter()
            .filter(|model| builtin_provider(&model.provider).is_some())
            .map(|model| ModelProfile {
                reference: model.reference(),
                efforts: BuiltinModel::efforts(&model),
                label: model.name,
            })
            .collect();
        let scripts = store.approved_scripts().await?;
        Ok(SettingsStatus {
            version: octoii_protocol::release::BUILD_VERSION.into(),
            uptime_secs,
            active_procs: self
                .kernel
                .processes()
                .filter(|proc| proc.host == local && !proc.state.is_terminal())
                .count()
                .try_into()
                .unwrap_or(u32::MAX),
            can_write: self.workspace_pending.current().is_none(),
            client_label: self
                .local_host_contact()
                .ok()
                .map(|contact| contact.profile.name),
            can_edit_client_label: self
                .mesh_endpoint
                .get()
                .is_some_and(|endpoint| endpoint.can_edit_name()),
            mesh: self
                .mesh_endpoint
                .get()
                .map(|endpoint| endpoint.settings_status()),
            peers,
            providers,
            models,
            script_generation: scripts.map(|scripts| ScriptGeneration {
                digest: scripts.config.digest,
                approved_at_ms: scripts.approved_at_ms,
                applied: self.automation.applied(scripts.config.digest),
            }),
            profiles,
        })
    }

    async fn settings_memory_scopes(
        &mut self,
    ) -> Result<(Vec<MemoryScope>, Vec<WorkspaceRegistration>)> {
        let store = self.store.clone();
        let workspaces: Vec<_> = self.kernel.workspaces().collect();
        let mut scopes = BTreeSet::from([MemoryScope::Global]);
        for workspace in &workspaces {
            scopes.insert(MemoryScope::Workspace(workspace.id));
            if let Some(repo) = store.memory_repo_binding(workspace).await?.flatten() {
                scopes.insert(MemoryScope::Repo(repo));
            }
        }
        self.check_settings_workspaces(&workspaces)?;
        Ok((scopes.into_iter().collect(), workspaces))
    }

    fn check_settings_workspaces(&self, expected: &[WorkspaceRegistration]) -> Result<()> {
        if !self.kernel.workspaces().eq(expected.iter().cloned()) {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::error::DaemonError;
    use {
        octoii_core::AccessMode,
        octoii_core::memory::{MemoryDraft, NoteAuthor},
        octoii_core::schedule::{ScheduleReply, ScheduleSpec, ScheduleTarget, Trigger},
        octoii_protocol::peer::{PeerChange, PeerReply, PeerScope, PeerStep},
        octoii_protocol::settings::{PreferenceChange, ProviderKey},
        octoii_protocol::syscall::Syscall,
    };

    use super::*;
    use crate::exec::test_hub::run_native_fixture;

    async fn call(manager: &ProcManager, request: SettingsRequest) -> Result<SettingsReply> {
        let reply = manager
            .call(
                &CallerPrincipal::human_root(),
                Syscall::Settings { request },
            )
            .await?;
        let SyscallReply::Settings(reply) = reply else {
            panic!("unexpected Settings reply")
        };
        Ok(*reply)
    }

    async fn approved_peer(manager: &ProcManager, change: PeerChange) -> SettingsReply {
        let SettingsReply::Review(review) = call(manager, SettingsRequest::ReviewPeer(change))
            .await
            .unwrap()
        else {
            panic!("missing peer review");
        };
        call(
            manager,
            SettingsRequest::DecidePeer {
                id: review.id,
                digest: review.digest,
                approved: true,
            },
        )
        .await
        .unwrap()
    }

    async fn mesh_host(path: &std::path::Path) -> (crate::LocalProfile, ProcManager) {
        let profile = crate::test_profile::init(path).await.unwrap();
        let mut manager = ProcManager::open(&profile, path.join("socket"), None)
            .await
            .unwrap();
        let endpoint = crate::peer_mesh::transport::ExecEndpoint::bind(&profile, Vec::new())
            .await
            .unwrap();
        manager.install_exec_endpoint(endpoint).await.unwrap();
        (profile, manager)
    }

    #[test]
    fn settings_approval_applies_the_exact_prepared_peer_change_once() {
        run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let mut manager = ProcManager::open(&profile, directory.path().join("socket"), None)
                .await
                .unwrap();
            let endpoint = crate::peer_mesh::transport::ExecEndpoint::bind(&profile, Vec::new())
                .await
                .unwrap();
            manager.install_exec_endpoint(endpoint).await.unwrap();
            let review_invite = || {
                SettingsRequest::ReviewPeer(PeerChange::Invite {
                    scope: PeerScope {
                        workspaces: Vec::new(),
                        ceiling: AccessMode::ReadOnly,
                    },
                })
            };
            let SettingsReply::Review(review) = call(&manager, review_invite()).await.unwrap()
            else {
                panic!("invitation escaped review");
            };
            assert!(review.text.contains("one-use peer invitation"));
            let decide = |digest, approved| SettingsRequest::DecidePeer {
                id: review.id,
                digest,
                approved,
            };
            let mut wrong = review.digest;
            wrong[0] ^= 1;
            assert!(matches!(
                call(&manager, decide(wrong, true)).await,
                Err(DaemonError::Gate(GateError::Unauthorized))
            ));
            let now = manager.now();
            let issued = call(&manager, decide(review.digest, true)).await.unwrap();
            assert!(matches!(
                issued,
                SettingsReply::Peer {
                    reply: PeerReply::Exchange {
                        step: PeerStep::ShareInvite, token: Some(_), sas: None, ..
                    },
                    expires_at_ms: Some(expires),
                } if (now + crate::peer_mesh::pairing::TTL_MS..=manager.now() + crate::peer_mesh::pairing::TTL_MS).contains(&expires)
            ));
            assert!(matches!(
                call(&manager, decide(review.digest, true)).await,
                Err(DaemonError::Gate(GateError::Expired))
            ));
            let SettingsReply::Review(review) = call(&manager, review_invite()).await.unwrap()
            else {
                panic!("missing second review");
            };
            assert_eq!(
                call(
                    &manager,
                    SettingsRequest::DecidePeer {
                        id: review.id,
                        digest: review.digest,
                        approved: false,
                    }
                )
                .await
                .unwrap(),
                SettingsReply::Ack
            );
            assert!(matches!(
                call(
                    &manager,
                    SettingsRequest::DecidePeer {
                        id: review.id,
                        digest: review.digest,
                        approved: true,
                    }
                )
                .await,
                Err(DaemonError::Gate(GateError::Expired))
            ));
        });
    }

    #[test]
    fn settings_keys_stay_in_secrets_and_preference_patches_preserve_other_fields() {
        run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let socket = directory.path().join("socket");
            let manager = ProcManager::open(&profile, socket.clone(), None)
                .await
                .unwrap();
            let change = PreferenceChange::DefaultModel(Some("openai/test-model".into()));
            call(&manager, SettingsRequest::SetPreference(change))
                .await
                .unwrap();
            let reply = call(
                &manager,
                SettingsRequest::SetPreference(PreferenceChange::RequireBiometrics(true)),
            )
            .await
            .unwrap();
            assert!(matches!(reply, SettingsReply::Preferences(preferences) if
                preferences.security.require_biometrics && preferences.default_model.as_deref() == Some("openai/test-model")));
            let key = ProviderKey("fixture_key_for_settings_testing".into());
            {
                let state = manager.state.clone();
                assert!(state.store.provider_key("openai").await.unwrap().is_none());
            }
            let store = SettingsRequest::StoreProviderKey {
                provider: "openai".into(),
                key: key.clone(),
            };
            assert!(!format!("{store:?}").contains(&key.0));
            assert_eq!(call(&manager, store).await.unwrap(), SettingsReply::Ack);
            manager.store.shutdown().await.unwrap();
            drop(manager);
            let manager = ProcManager::open(&profile, socket, None).await.unwrap();
            let state = manager.state.clone();
            assert_eq!(
                state.store.provider_key("openai").await.unwrap(),
                Some(key.clone())
            );
            drop(state);
            let status = call(&manager, SettingsRequest::Status).await.unwrap();
            assert!(
                !postcard::to_stdvec(&status)
                    .unwrap()
                    .windows(key.0.len())
                    .any(|part| part == key.0.as_bytes())
            );
            assert!(matches!(status, SettingsReply::Status(status) if
                status.providers.iter().any(|provider| provider.id == "openai" && provider.key_configured == Some(true))));
        });
    }

    #[test]
    fn settings_pairing_projects_the_original_deadline_at_every_stage() {
        run_native_fixture(|| async {
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            let (left_profile, left) = mesh_host(left_dir.path()).await;
            let (right_profile, right) = mesh_host(right_dir.path()).await;
            let scope = PeerScope {
                workspaces: Vec::new(),
                ceiling: AccessMode::ReadOnly,
            };
            let SettingsReply::Peer {
                reply:
                    PeerReply::Exchange {
                        token: Some(invite),
                        ..
                    },
                expires_at_ms: Some(deadline),
            } = approved_peer(
                &left,
                PeerChange::Invite {
                    scope: scope.clone(),
                },
            )
            .await
            else {
                panic!("missing signed invite");
            };
            let join = |token: String, sas: Option<String>| PeerChange::Join {
                token,
                sas,
                scope: scope.clone(),
            };
            let unpack = |outcome, expected| {
                let SettingsReply::Peer {
                    reply:
                        PeerReply::Exchange {
                            step,
                            peer,
                            token,
                            sas,
                        },
                    expires_at_ms: Some(expires),
                } = outcome
                else {
                    panic!("incomplete pairing exchange")
                };
                assert_eq!(step, expected);
                assert_eq!(expires, deadline);
                (peer, token, sas)
            };
            let (_, response, _) = unpack(
                approved_peer(&right, join(invite, None)).await,
                PeerStep::ShareResponse,
            );
            let (_, challenge, left_sas) = unpack(
                approved_peer(&left, join(response.unwrap(), None)).await,
                PeerStep::ShareChallenge,
            );
            let challenge = challenge.unwrap();
            let (_, token, right_sas) = unpack(
                approved_peer(&right, join(challenge.clone(), None)).await,
                PeerStep::ConfirmChallenge,
            );
            assert_eq!(token, None);
            assert_eq!(right_sas, left_sas);
            assert!(
                right_sas.as_ref().is_some_and(
                    |sas| sas.len() == 6 && sas.bytes().all(|byte| byte.is_ascii_digit())
                )
            );
            let (_, confirmation, _) = unpack(
                approved_peer(&right, join(challenge, right_sas)).await,
                PeerStep::ShareConfirmation,
            );
            let confirmation = confirmation.unwrap();
            let (_, token, returned_sas) = unpack(
                approved_peer(&left, join(confirmation.clone(), None)).await,
                PeerStep::ConfirmPeer,
            );
            assert_eq!(token, None);
            assert_eq!(returned_sas, left_sas);
            assert!(
                !left
                    .exec_endpoint()
                    .unwrap()
                    .enrolled(right_profile.host_id())
            );
            let (_, receipt, _) = unpack(
                approved_peer(&left, join(confirmation, left_sas)).await,
                PeerStep::ShareReceipt,
            );
            assert!(
                !right
                    .exec_endpoint()
                    .unwrap()
                    .enrolled(left_profile.host_id())
            );
            let (peer, _, _) = unpack(
                approved_peer(&right, join(receipt.unwrap(), None)).await,
                PeerStep::Enrolled,
            );
            assert_eq!(peer, Some(left_profile.host_id()));
            assert!(
                right
                    .exec_endpoint()
                    .unwrap()
                    .enrolled(left_profile.host_id())
            );
            assert!(
                left.exec_endpoint()
                    .unwrap()
                    .enrolled(right_profile.host_id())
            );
            let local = left.state.clone().local_host_contact().unwrap();
            assert_eq!(local.host_id, left_profile.host_id());
            assert_eq!(
                call(
                    &left,
                    SettingsRequest::SetClientLabel("settings-host".into())
                )
                .await
                .unwrap(),
                SettingsReply::Ack
            );
            let updated = left.state.clone().local_host_contact().unwrap();
            assert_eq!(updated.host_id, local.host_id);
            assert_eq!(updated.profile.name, "settings-host");
            assert!(updated.verify().is_ok());
            assert!(updated.issued_ms > local.issued_ms);
        });
    }

    #[test]
    fn settings_schedule_change_rejects_a_stale_review() {
        run_native_fixture(|| async {
            let profile_dir = tempfile::tempdir().unwrap();
            let workspace_dir = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(profile_dir.path()).await.unwrap();
            let manager = ProcManager::open(&profile, profile_dir.path().join("socket"), None)
                .await
                .unwrap();
            let human = CallerPrincipal::human_root();
            let SyscallReply::Workspace(workspace) = manager
                .call(
                    &human,
                    Syscall::WorkspaceRegister {
                        path: workspace_dir.path().into(),
                        id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing workspace")
            };
            let SyscallReply::Session(session) = manager
                .call(
                    &human,
                    Syscall::SessionCreate {
                        workspace: workspace.id,
                        title: "Settings test".into(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing session")
            };
            let SyscallReply::Schedule(ScheduleReply::Item(created)) = manager
                .call(
                    &human,
                    Syscall::Schedule {
                        request: ScheduleRequest::Create {
                            schedule: ScheduleSpec {
                                session: session.id,
                                title: "Reminder".into(),
                                host: None,
                                trigger: Trigger::Once {
                                    at_ms: manager.now() + 60_000,
                                },
                                target: ScheduleTarget::Notify {
                                    title: "Reminder".into(),
                                    body: "Fixture".into(),
                                },
                                policy: Default::default(),
                            },
                        },
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing schedule")
            };
            let expected = Box::new(created.schedule);
            let disable = Syscall::Settings {
                request: SettingsRequest::EditSchedule {
                    expected: expected.clone(),
                    edit: ScheduleEdit::SetEnabled(false),
                },
            };
            let SyscallReply::Schedule(ScheduleReply::Item(disabled)) =
                manager.call(&human, disable).await.unwrap()
            else {
                panic!("missing changed schedule")
            };
            assert!(!disabled.schedule.enabled);
            let attempted = Syscall::Settings {
                request: SettingsRequest::EditSchedule {
                    expected,
                    edit: ScheduleEdit::Run,
                },
            };
            assert!(matches!(manager.call(&human, attempted).await,
                Err(DaemonError::Gate(GateError::InvalidRequest(message))) if message == "The schedule changed after review"));
        });
    }

    #[test]
    fn settings_memory_cleanup_preserves_pinned_and_visited_notes() {
        run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let manager = ProcManager::open(&profile, directory.path().join("socket"), None)
                .await
                .unwrap();
            {
                let state = manager.state.clone();
                let scope = MemoryScope::Global;
                for (id, pinned) in [("unused", false), ("visited", false), ("pinned", true)] {
                    state
                        .store
                        .set_memory(
                            MemoryDraft {
                                id: id.into(),
                                scope,
                                pinned,
                                title: id.into(),
                                body: "Fixture note".into(),
                                tags: Vec::new(),
                            },
                            NoteAuthor::Human,
                            1_000,
                        )
                        .await
                        .unwrap();
                }
                state
                    .store
                    .get_memory(&[scope], "visited", Some(2_000))
                    .await
                    .unwrap();
            }
            assert_eq!(
                call(&manager, SettingsRequest::ArchiveExpiredMemory)
                    .await
                    .unwrap(),
                SettingsReply::ArchivedMemory(1)
            );
            let SettingsReply::Memory(notes) =
                call(&manager, SettingsRequest::Memory).await.unwrap()
            else {
                panic!("missing Memory projection");
            };
            let archived: Vec<_> = notes
                .iter()
                .filter(|note| note.archived_at_ms.is_some())
                .map(|note| note.id.as_str())
                .collect();
            assert_eq!(archived, ["unused"]);
        });
    }
}
