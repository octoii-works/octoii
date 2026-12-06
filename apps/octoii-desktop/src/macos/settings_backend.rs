//! Authenticated Settings requests issued by the desktop host.

use std::{
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use octoii_client::{
    ipc::{read_frame, write_frame},
    rpc::{ModelChoice, OctoiiClient, PROTOCOL},
};
use octoii_core::{
    AccessMode, HostId, ProcHost, Syscall, SyscallReply,
    memory::{MemoryContext, MemoryNote, MemoryReply, MemoryRequest},
    peer::{PeerChange, PeerReply, PeerScope, PeerStep},
    schedule::{ScheduleId, ScheduleReply, ScheduleRequest, ScheduleView},
    secrets::Redacted,
    settings::{
        OperatorReview, PeerPath, PeerRoute, PreferenceChange, ProviderKey, ScheduleEdit,
        SettingsReply, SettingsRequest, review_digest,
    },
};
use octoii_script::config::{CheckedConfig, check_graph};
use octoii_ui::{
    model::{ACTIONS, BindingSource},
    settings::{
        DaemonSettings, DaemonState, HostCeiling, HostSettings, ProviderSettings, ScriptSettings,
        SettingsAction, SettingsSnapshot, ShortcutSettings,
    },
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

const READ_TIMEOUT: Duration = Duration::from_secs(5);
const OPERATOR_TIMEOUT: Duration = Duration::from_secs(180);
const SERVICE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub(super) struct SettingsBackend {
    directory: PathBuf,
    daemon: PathBuf,
    script_diagnostic: Arc<Mutex<Option<String>>>,
}

pub(super) enum SettingsOutcome {
    Done(String),
    Review(SettingsReview),
    Pairing(PairingExchange),
    Memory(MemoryNote),
    Copy(String),
}

pub(super) struct SettingsReview {
    digest: [u8; 32],
    text: String,
    operation: ReviewedOperation,
}

enum ReviewedOperation {
    Peer([u8; 32]),
    Service(&'static str),
    Syscall(Box<Syscall>, &'static str),
}

impl ReviewedOperation {
    fn syscall(call: Syscall, notice: &'static str) -> Self {
        Self::Syscall(Box::new(call), notice)
    }
}

impl SettingsReview {
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn digest(&self) -> [u8; 32] {
        self.digest
    }

    fn local(text: String, operation: ReviewedOperation) -> SettingsOutcome {
        static NEXT_REVIEW: AtomicU64 = AtomicU64::new(0);
        let mut id = [0; 32];
        id[..8].copy_from_slice(&NEXT_REVIEW.fetch_add(1, Ordering::Relaxed).to_be_bytes());
        let digest = review_digest(HostId([0; 32]), &id, &text);
        SettingsOutcome::Review(Self {
            digest,
            text,
            operation,
        })
    }
}

pub(super) struct PairingExchange {
    pub(super) step: PeerStep,
    pub(super) peer: Option<HostId>,
    pub(super) token: Option<Redacted<String>>,
    pub(super) sas: Option<Redacted<String>>,
    pub(super) expires_at_ms: Option<u64>,
}

#[derive(serde::Deserialize)]
struct ServiceStatus {
    socket_listening: bool,
    launch_agent: bool,
    keychain_locked: Option<bool>,
}

impl SettingsBackend {
    pub(super) fn new(directory: PathBuf, daemon: PathBuf) -> Self {
        Self {
            directory,
            daemon,
            script_diagnostic: Default::default(),
        }
    }

    pub(super) async fn read(&self, window: Option<&OctoiiClient>) -> SettingsSnapshot {
        let mut snapshot = SettingsSnapshot::default();
        snapshot.general.app_version = Some(env!("CARGO_PKG_VERSION").into());
        snapshot.shortcuts = shortcuts(None);
        let service = self.service_status();
        let Some(window) = window else {
            apply_service_status(&mut snapshot, service.await);
            return snapshot;
        };
        let (service, status, preferences, memory, schedules, config) = tokio::join!(
            service,
            projection(window, settings(SettingsRequest::Status)),
            projection(window, Syscall::Preferences),
            projection(window, settings(SettingsRequest::Memory)),
            projection(
                window,
                Syscall::Schedule {
                    request: ScheduleRequest::List { session: None }
                }
            ),
            projection(window, Syscall::ApprovedConfig),
        );
        apply_service_status(&mut snapshot, service);
        let mut can_write = false;
        if let Some(SyscallReply::Settings(status)) = status
            && let SettingsReply::Status(status) = *status
        {
            can_write = status.can_write;
            snapshot.daemon = DaemonSettings {
                state: DaemonState::Running,
                version: Some(status.version),
                uptime_secs: Some(status.uptime_secs),
                active_procs: Some(status.active_procs as usize),
                protocol: Some(PROTOCOL.into()),
                listener: status
                    .mesh
                    .as_ref()
                    .map(|_| "X25519MLKEM768 · Listening".into()),
                lan: status.mesh.as_ref().map(|mesh| {
                    if mesh.lan_discovery {
                        "mDNS active"
                    } else {
                        "mDNS unavailable"
                    }
                    .into()
                }),
                tailnet: status.mesh.as_ref().map(|mesh| {
                    if mesh.tailnet_bound {
                        "Bound"
                    } else {
                        "No bound address"
                    }
                    .into()
                }),
            };
            snapshot.general.client_label = status.client_label;
            snapshot.capabilities.edit_client_label = can_write && status.can_edit_client_label;
            snapshot.allow_relay = status.mesh.as_ref().map(|mesh| mesh.allow_relay);
            snapshot.capabilities.add_remote_host = can_write && status.mesh.is_some();
            snapshot.capabilities.mobile_pairing = can_write && status.mesh.is_some();
            snapshot.capabilities.copy_host_install = status.mesh.is_some();
            snapshot.capabilities.write_provider_keys = can_write
                && status
                    .providers
                    .iter()
                    .any(|provider| provider.key_configured.is_some());
            snapshot.capabilities.reload_scripts = can_write;
            snapshot.hosts = status.peers.map(|peers| {
                peers
                    .into_iter()
                    .map(|peer| {
                        let online = peer.profile.online;
                        HostSettings {
                            profile: peer.profile,
                            ceilings: peer
                                .ceilings
                                .into_iter()
                                .map(|(workspace, label, ceiling)| HostCeiling {
                                    workspace,
                                    label,
                                    ceiling,
                                    editable: can_write,
                                })
                                .collect(),
                            connectivity: Some(peer_connectivity(online, peer.path)),
                            can_upgrade: can_write && online && peer.upgrade_available,
                            can_revoke: can_write,
                        }
                    })
                    .collect()
            });
            snapshot.providers = Some(
                status
                    .providers
                    .into_iter()
                    .map(|provider| ProviderSettings {
                        id: provider.id,
                        label: provider.label,
                        detail: provider.detail,
                        credential_configured: provider.key_configured,
                        can_check: provider.can_check,
                    })
                    .collect(),
            );
            snapshot.models = status
                .models
                .into_iter()
                .map(|model| ModelChoice {
                    reference: model.reference,
                    label: model.label,
                    efforts: model.efforts,
                })
                .collect();
            snapshot.profiles = status.profiles;
            snapshot.scripts = Some(ScriptSettings {
                status: match status.script_generation {
                    Some(generation) if generation.applied => "Approved configuration active",
                    Some(_) => "Approved configuration awaiting application",
                    None => "No approved configuration",
                }
                .into(),
                diagnostics: self
                    .script_diagnostic
                    .lock()
                    .ok()
                    .and_then(|diagnostic| diagnostic.clone())
                    .into_iter()
                    .collect(),
            });
        }
        if let Some(SyscallReply::Preferences(preferences)) = preferences {
            snapshot.preferences = Some(preferences);
            snapshot.capabilities.edit_preferences = can_write;
        }
        if let Some(SyscallReply::Settings(memory)) = memory
            && let SettingsReply::Memory(memory) = *memory
        {
            snapshot.memory = Some(memory);
            snapshot.capabilities.clean_memory = can_write;
        }
        if let Some(SyscallReply::Schedule(ScheduleReply::List(schedules))) = schedules {
            snapshot.schedules = Some(schedules);
            snapshot.capabilities.edit_schedules = can_write;
        }
        if let Some(SyscallReply::ApprovedConfig(Some(bytes))) = config
            && let Ok(config) = serde_json::from_slice::<CheckedConfig>(&bytes)
        {
            snapshot.shortcuts = shortcuts(Some(&config));
        }
        snapshot
    }

    pub(super) async fn perform(&self, action: SettingsAction) -> Result<SettingsOutcome, String> {
        use SettingsAction::*;
        match action {
            Refresh => Ok(SettingsOutcome::Done(String::new())),
            StartDaemon => self.service("start", "Daemon startup requested").await,
            UnlockDaemon => self.service("unlock", "Profile Keychain unlocked").await,
            RestartDaemon => Ok(SettingsReview::local(
                "Restart the daemon registered for this profile? Running work may be interrupted.".into(),
                ReviewedOperation::Service("restart"),
            )),
            StopDaemon => Ok(SettingsReview::local(
                "Stop the daemon registered for this profile? Running work may be interrupted.".into(),
                ReviewedOperation::Service("stop"),
            )),
            StartMobilePairing => self.request_peer(PeerChange::Invite {
                scope: PeerScope { workspaces: Vec::new(), ceiling: AccessMode::ReadOnly },
            }).await,
            UpgradeHost(host) => self.request_peer(PeerChange::Upgrade { host: Some(ProcHost::Id(host)) }).await,
            RevokeHost(host) => self.request_peer(PeerChange::Revoke { host: ProcHost::Id(host) }).await,
            SetHostCeiling(host, workspace, ceiling) => self.request_peer(PeerChange::Grant {
                host: ProcHost::Id(host), workspace, ceiling,
            }).await,
            SetDefaultModel(model) => self.set_preference(PreferenceChange::DefaultModel(model)).await,
            SetDefaultProcBudget(budget) => self.set_preference(PreferenceChange::DefaultProcBudget(budget)).await,
            SetClientLabel(label) => {
                if !octoii_core::HostProfile::valid_name(&label) {
                    return Err("Use 1–63 ASCII letters, digits, hyphens or underscores. Start with a letter or digit.".into());
                }
                Ok(SettingsReview::local(
                    format!("Publish “{label}” as this host’s name on the mesh?"),
                    ReviewedOperation::syscall(
                        settings(SettingsRequest::SetClientLabel(label)),
                        "Host name updated",
                    ),
                ))
            }
            SetBiometrics(required) => Ok(SettingsReview::local(
                if required { "Require biometric authentication for security approvals?" }
                else { "Allow security approvals with explicit confirmation alone?" }.into(),
                ReviewedOperation::syscall(
                    settings(SettingsRequest::SetPreference(PreferenceChange::RequireBiometrics(required))),
                    "Approval policy saved",
                ),
            )),
            CheckProvider(provider) => {
                match self.operator_settings(SettingsRequest::CheckProvider { provider }).await? {
                    SettingsReply::ProviderReachable => Ok(SettingsOutcome::Done("Provider connection verified".into())),
                    _ => Err(unexpected_reply()),
                }
            }
            CheckAndReloadScripts => self.review_scripts().await,
            OpenMemory(scope, id) => {
                let request = MemoryRequest::Get { context: MemoryContext { workspace: None, scope: Some(scope) }, id };
                match self.operator(Syscall::Memory { request }).await? {
                    SyscallReply::Memory(MemoryReply::Note { note, .. }) => Ok(SettingsOutcome::Memory(note)),
                    _ => Err(unexpected_reply()),
                }
            }
            CleanMemory => Ok(SettingsReview::local(
                "Archive up to 256 unpinned notes that are at least 90 days old and have never been opened?".into(),
                ReviewedOperation::syscall(settings(SettingsRequest::ArchiveExpiredMemory), "Memory cleanup finished"),
            )),
            SetScheduleEnabled(id, enabled) => self.review_schedule(id, Some(enabled)).await,
            RunSchedule(id) => self.review_schedule(id, None).await,
            CopyHostInstall => Ok(SettingsOutcome::Copy("octoii peer bootstrap 'ssh://user@host'".into())),
            AddRemoteHost => Err("Enter an SSH destination or a signed pairing token".into()),
            WriteProviderKey(_) => Err("Enter the provider key in the protected credential editor".into()),
            _ => Err("This setting is unavailable on the current host".into()),
        }
    }

    pub(super) async fn request_peer(&self, change: PeerChange) -> Result<SettingsOutcome, String> {
        match self
            .operator_settings(SettingsRequest::ReviewPeer(change))
            .await?
        {
            SettingsReply::Review(OperatorReview { id, digest, text }) => {
                Ok(SettingsOutcome::Review(SettingsReview {
                    digest,
                    text,
                    operation: ReviewedOperation::Peer(id),
                }))
            }
            _ => Err(unexpected_reply()),
        }
    }

    pub(super) async fn write_provider_key(
        &self,
        provider: String,
        key: String,
    ) -> Result<SettingsOutcome, String> {
        match self
            .operator_settings(SettingsRequest::StoreProviderKey {
                provider,
                key: ProviderKey(key),
            })
            .await?
        {
            SettingsReply::Ack => Ok(SettingsOutcome::Done("Provider key saved".into())),
            _ => Err(unexpected_reply()),
        }
    }

    pub(super) async fn register_workspace(&self, path: PathBuf) -> Result<(), String> {
        match self
            .operator(Syscall::WorkspaceRegister { path, id: None })
            .await?
        {
            SyscallReply::Workspace(_) => Ok(()),
            _ => Err(unexpected_reply()),
        }
    }

    pub(super) async fn confirm(
        &self,
        review: SettingsReview,
        approved: bool,
    ) -> Result<SettingsOutcome, String> {
        match review.operation {
            ReviewedOperation::Peer(id) => {
                match self
                    .operator_settings(SettingsRequest::DecidePeer {
                        id,
                        digest: review.digest,
                        approved,
                    })
                    .await?
                {
                    SettingsReply::Ack if !approved => {
                        Ok(SettingsOutcome::Done("Review declined".into()))
                    }
                    SettingsReply::Peer {
                        reply,
                        expires_at_ms,
                    } => peer_outcome(reply, expires_at_ms),
                    _ => Err(unexpected_reply()),
                }
            }
            _ if !approved => Ok(SettingsOutcome::Done("Review declined".into())),
            ReviewedOperation::Service("restart") => {
                self.service("restart", "Daemon restart requested").await
            }
            ReviewedOperation::Service("stop") => self.service("stop", "Daemon stopped").await,
            ReviewedOperation::Service(_) => Err(unexpected_reply()),
            ReviewedOperation::Syscall(call, notice) => match self.operator(*call).await? {
                SyscallReply::Settings(reply) => match *reply {
                    SettingsReply::Preferences(_) | SettingsReply::Ack => {
                        Ok(SettingsOutcome::Done(notice.into()))
                    }
                    SettingsReply::ArchivedMemory(count) => Ok(SettingsOutcome::Done(format!(
                        "Archived {count} unused notes"
                    ))),
                    _ => Err(unexpected_reply()),
                },
                SyscallReply::Ack | SyscallReply::Schedule(ScheduleReply::Item(_)) => {
                    Ok(SettingsOutcome::Done(notice.into()))
                }
                _ => Err(unexpected_reply()),
            },
        }
    }

    async fn set_preference(&self, change: PreferenceChange) -> Result<SettingsOutcome, String> {
        match self
            .operator_settings(SettingsRequest::SetPreference(change))
            .await?
        {
            SettingsReply::Preferences(_) => Ok(SettingsOutcome::Done("Preference saved".into())),
            _ => Err(unexpected_reply()),
        }
    }

    async fn review_scripts(&self) -> Result<SettingsOutcome, String> {
        let root = self.directory.join("scripts");
        let result = tokio::task::spawn_blocking(move || check_graph(&root))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.diagnostic());
        if let Ok(mut diagnostic) = self.script_diagnostic.lock() {
            *diagnostic = result.as_ref().err().cloned();
        }
        let checked = result?;
        let digest = checked
            .digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let text = format!(
            "Apply checked local scripts?\n{} shortcuts · {} pickers · {} schedules\nConfiguration fingerprint {digest}",
            checked.shortcuts.len(),
            checked.pickers.len(),
            checked.schedules.len(),
        );
        Ok(SettingsReview::local(
            text,
            ReviewedOperation::syscall(
                Syscall::ApproveConfig {
                    digest: checked.digest,
                },
                "Reviewed scripts applied",
            ),
        ))
    }

    async fn review_schedule(
        &self,
        id: ScheduleId,
        enabled: Option<bool>,
    ) -> Result<SettingsOutcome, String> {
        let SyscallReply::Schedule(ScheduleReply::List(schedules)) = self
            .operator(Syscall::Schedule {
                request: ScheduleRequest::List { session: None },
            })
            .await?
        else {
            return Err(unexpected_reply());
        };
        let schedule = exact_schedule(&schedules, id)?;
        let session = schedule.schedule.session;
        let (edit, summary, done) = match enabled {
            Some(enabled) => (
                ScheduleEdit::SetEnabled(enabled),
                if enabled { "Enable" } else { "Disable" },
                "Schedule updated",
            ),
            None => (ScheduleEdit::Run, "Run", "Schedule run requested"),
        };
        Ok(SettingsReview::local(
            format!(
                "{summary} “{}”?\nSession {session}\nSchedule {id}",
                schedule.schedule.title
            ),
            ReviewedOperation::syscall(
                settings(SettingsRequest::EditSchedule {
                    expected: Box::new(schedule.schedule.clone()),
                    edit,
                }),
                done,
            ),
        ))
    }

    async fn operator_settings(&self, request: SettingsRequest) -> Result<SettingsReply, String> {
        match self.operator(settings(request)).await? {
            SyscallReply::Settings(reply) => Ok(*reply),
            _ => Err(unexpected_reply()),
        }
    }

    async fn operator(&self, call: Syscall) -> Result<SyscallReply, String> {
        timeout(OPERATOR_TIMEOUT, async {
            let mut child = self
                .command("__settings-operator")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| error.to_string())?;
            let mut input = child.stdin.take().ok_or_else(unexpected_reply)?;
            let mut output = child.stdout.take().ok_or_else(unexpected_reply)?;
            write_frame(&mut input, &call)
                .await
                .map_err(|error| error.to_string())?;
            input.shutdown().await.map_err(|error| error.to_string())?;
            drop(input);
            let result = read_frame::<Result<SyscallReply, String>>(&mut output).await;
            if !child
                .wait()
                .await
                .map_err(|error| error.to_string())?
                .success()
            {
                return Err("Local operator request was unavailable".into());
            }
            result.map_err(|_| unexpected_reply())?
        })
        .await
        .map_err(|_| "The operator request did not return a result in time".to_owned())?
    }

    async fn service_status(&self) -> Option<ServiceStatus> {
        let output = timeout(
            READ_TIMEOUT,
            self.command("__settings-service")
                .arg("status")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        output
            .status
            .success()
            .then(|| serde_json::from_slice(&output.stdout).ok())
            .flatten()
    }

    async fn service(&self, operation: &str, notice: &str) -> Result<SettingsOutcome, String> {
        let result = timeout(
            SERVICE_TIMEOUT,
            self.command("__settings-service")
                .arg(operation)
                .stdin(Stdio::null())
                .output(),
        )
        .await
        .map_err(|_| "The daemon service action did not finish in time".to_owned())?
        .map_err(|error| error.to_string())?;
        if result.status.success() {
            return Ok(SettingsOutcome::Done(notice.into()));
        }
        let detail = String::from_utf8_lossy(&result.stderr);
        Err(detail
            .lines()
            .last()
            .unwrap_or("The daemon service action failed")
            .chars()
            .filter(|ch| !ch.is_control())
            .take(240)
            .collect())
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(&self.daemon);
        command
            .arg("--data-dir")
            .arg(&self.directory)
            .arg(name)
            .kill_on_drop(true);
        command
    }
}

fn exact_schedule(schedules: &[ScheduleView], id: ScheduleId) -> Result<&ScheduleView, String> {
    let mut matches = schedules
        .iter()
        .filter(|schedule| schedule.schedule.id == id);
    let schedule = matches
        .next()
        .ok_or("The schedule is no longer available")?;
    if matches.next().is_some() {
        return Err("The schedule ID is ambiguous".into());
    }
    Ok(schedule)
}

fn peer_outcome(reply: PeerReply, expires_at_ms: Option<u64>) -> Result<SettingsOutcome, String> {
    match reply {
        PeerReply::Exchange {
            step,
            peer,
            token,
            sas,
        } => Ok(SettingsOutcome::Pairing(PairingExchange {
            step,
            peer,
            token: token.map(Redacted::new),
            sas: sas.map(Redacted::new),
            expires_at_ms,
        })),
        PeerReply::Upgraded(results) => {
            let failed: Vec<_> = results
                .iter()
                .filter_map(|item| item.error.as_ref())
                .cloned()
                .collect();
            if failed.is_empty() {
                Ok(SettingsOutcome::Done("Peer upgrade verified".into()))
            } else {
                Err(failed.join("\n"))
            }
        }
        PeerReply::Ack => Ok(SettingsOutcome::Done("Peer permissions updated".into())),
        PeerReply::Revoked(report) if report.pending > 0 || report.envelopes_pending > 0 => Ok(
            SettingsOutcome::Done("Peer revoked. Encrypted roster updates are pending".into()),
        ),
        PeerReply::Revoked(_) => Ok(SettingsOutcome::Done("Peer revoked".into())),
        PeerReply::Hosts(_) => Err(unexpected_reply()),
    }
}

fn apply_service_status(snapshot: &mut SettingsSnapshot, status: Option<ServiceStatus>) {
    let Some(status) = status else { return };
    snapshot.capabilities.daemon_lifecycle = status.launch_agent || !status.socket_listening;
    snapshot.capabilities.unlock_daemon = status.keychain_locked == Some(true);
    snapshot.daemon.state = if status.socket_listening {
        DaemonState::Unavailable
    } else if status.keychain_locked == Some(true) {
        DaemonState::Locked
    } else {
        DaemonState::Stopped
    };
}

fn peer_connectivity(online: bool, path: Option<PeerPath>) -> String {
    if let Some(path) = path {
        let route = match path.route {
            PeerRoute::Direct => "Direct",
            PeerRoute::Ice => "ICE",
            PeerRoute::Relay => "Relay",
            PeerRoute::Custom => "Custom route",
        };
        format!("{route} · {} ms", path.rtt_ms)
    } else if online {
        "Recently verified".into()
    } else {
        "Offline".into()
    }
}

fn shortcuts(config: Option<&CheckedConfig>) -> Vec<ShortcutSettings> {
    let mut shortcuts: Vec<_> = ACTIONS
        .iter()
        .map(|action| {
            let configured = config.and_then(|config| {
                config
                    .shortcuts
                    .iter()
                    .find(|shortcut| shortcut.action == action.id)
            });
            ShortcutSettings {
                action: action.id.into(),
                title: action.title.into(),
                chord: configured
                    .map(|shortcut| shortcut.chord.clone())
                    .or_else(|| action.shortcut.map(|shortcut| shortcut.sequence.join(" "))),
                source: configured.map_or(action.source, |shortcut| BindingSource::UserConfig {
                    line: shortcut.source.line,
                }),
                conflict: false,
            }
        })
        .collect();
    let normalized: Vec<_> = shortcuts
        .iter()
        .map(|shortcut| shortcut.chord.as_deref().map(chord_key))
        .collect();
    for (index, row) in shortcuts.iter_mut().enumerate() {
        row.conflict = normalized[index].as_ref().is_some_and(|chord| {
            normalized
                .iter()
                .enumerate()
                .any(|(other, candidate)| other != index && candidate.as_ref() == Some(chord))
        });
    }
    shortcuts
}

fn chord_key(chord: &str) -> String {
    chord
        .to_lowercase()
        .replace("⌘", "mod+")
        .replace("⇧", "shift+")
        .replace("⌥", "alt+")
        .replace("⌃", "ctrl+")
        .replace("↩", "return")
}

fn settings(request: SettingsRequest) -> Syscall {
    Syscall::Settings { request }
}

async fn projection(window: &OctoiiClient, call: Syscall) -> Option<SyscallReply> {
    timeout(READ_TIMEOUT, window.call_syscall(call))
        .await
        .ok()?
        .ok()
}

fn unexpected_reply() -> String {
    "Unexpected reply from the daemon".into()
}
