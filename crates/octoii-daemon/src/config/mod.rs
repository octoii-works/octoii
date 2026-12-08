//! Read-only configuration publication. Files are checked before exchanging a snapshot.

mod actions;

pub(crate) use actions::{ActionOrigin, ActiveActions};

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    rc::Rc,
};

use octoii_core::{GateError, HostId, WorkspaceId, WorkspaceIdentity, WorkspaceRegistration};
use octoii_protocol::{
    config::{MAX_CONFIG_BYTES, McpServer, OctoiiConfig},
    config_rpc::{ConfigDiagnostic, ConfigEvent, ConfigSnapshot, WorkspaceConfigReview},
};
use tokio::sync::{Mutex, broadcast};

type CheckedResult<T> = std::result::Result<T, ConfigDiagnostic>;

use crate::{
    error::DaemonError,
    exec::Result,
    kernel_auth::{KernelAuth, config_policy::ConfigPolicy},
    store::{StoreActor, WorkspaceConfigApproval},
    synced_home::Layer,
};

const PROFILE_PATH: &str = "octoii.jsonc";

#[derive(Clone)]
pub(crate) struct ConfigLoader(Rc<Loader>);

struct Loader {
    directory: PathBuf,
    identity: WorkspaceIdentity,
    managed_mcp: Option<McpServer>,
    profile: RefCell<Slot>,
    workspaces: RefCell<BTreeMap<WorkspaceId, Slot>>,
    profile_reload: Mutex<()>,
    loading: RefCell<BTreeSet<WorkspaceId>>,
    events: broadcast::Sender<ConfigEvent>,
    cursor: Cell<Option<WorkspaceId>>,
}

#[derive(Default)]
struct Slot {
    published: Option<Rc<Published>>,
    diagnostic: Option<ConfigDiagnostic>,
}

struct Published {
    config: OctoiiConfig,
    source: [u8; 32],
    profile_source: [u8; 32],
    workspace: Option<WorkspaceRegistration>,
    snapshot: ConfigSnapshot,
    safe_snapshot: Option<ConfigSnapshot>,
}

struct Checked {
    config: OctoiiConfig,
    digest: [u8; 32],
}

struct ReloadPermit<'a> {
    loading: &'a RefCell<BTreeSet<WorkspaceId>>,
    scope: WorkspaceId,
}

impl Drop for ReloadPermit<'_> {
    fn drop(&mut self) {
        self.loading.borrow_mut().remove(&self.scope);
    }
}

impl ConfigLoader {
    pub(crate) fn new(
        directory: PathBuf,
        identity: WorkspaceIdentity,
        managed_mcp: Option<McpServer>,
    ) -> Self {
        Self(Rc::new(Loader {
            directory,
            identity,
            managed_mcp,
            profile: Default::default(),
            workspaces: Default::default(),
            profile_reload: Default::default(),
            loading: Default::default(),
            events: broadcast::channel(64).0,
            cursor: Default::default(),
        }))
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<ConfigEvent> {
        self.0.events.subscribe()
    }

    pub(crate) fn last_diagnostic(&self, workspace: Option<WorkspaceId>) -> Option<ConfigEvent> {
        let diagnostic = match workspace {
            None => self.0.profile.borrow().diagnostic.clone(),
            Some(id) => self.0.workspaces.borrow().get(&id)?.diagnostic.clone(),
        }?;
        Some(ConfigEvent::Diagnostic {
            workspace,
            diagnostic,
        })
    }

    pub(crate) fn snapshot(&self, scope: Option<&WorkspaceRegistration>) -> Result<ConfigSnapshot> {
        self.snapshot_after_read(scope, false)
    }

    fn snapshot_after_read(
        &self,
        scope: Option<&WorkspaceRegistration>,
        read_failed: bool,
    ) -> Result<ConfigSnapshot> {
        let profile = self.published(None).ok_or_else(unavailable)?;
        let Some(scope) = scope else {
            return Ok(profile.snapshot.clone());
        };
        let published = self
            .published(Some(scope))
            .filter(|published| published.profile_source == profile.source)
            .ok_or_else(unavailable)?;
        let invalid = read_failed || self.last_diagnostic(Some(scope.id)).is_some();
        Ok(if invalid {
            published
                .safe_snapshot
                .as_ref()
                .unwrap_or(&published.snapshot)
                .clone()
        } else {
            published.snapshot.clone()
        })
    }

    pub(crate) fn policies(&self, scope: Option<&WorkspaceRegistration>) -> Result<ConfigPolicy> {
        let profile = self.published(None).ok_or_else(unavailable)?;
        let workspace = scope
            .map(|workspace| {
                self.published(Some(workspace))
                    .map(|published| published.config.policy.clone())
                    .ok_or_else(unavailable)
            })
            .transpose()?;
        Ok(ConfigPolicy::new(profile.config.policy.clone(), workspace))
    }

    pub(crate) async fn ensure_workspace(
        &self,
        kernel: &KernelAuth,
        store: &StoreActor,
        scope: &WorkspaceRegistration,
    ) -> Result<()> {
        let profile = self.published(None).ok_or_else(unavailable)?;
        let exists = self.published(Some(scope));
        if exists
            .as_ref()
            .is_some_and(|published| published.profile_source == profile.source)
        {
            return Ok(());
        }
        if let Err(error) = self.reload_workspace(kernel, store, scope, None).await
            && self.published(Some(scope)).is_none()
        {
            return Err(error);
        }
        current_workspace(kernel, scope)
    }

    pub(crate) async fn check(
        &self,
        kernel: &KernelAuth,
        store: &StoreActor,
        scope: Option<&WorkspaceRegistration>,
    ) -> Result<ConfigSnapshot> {
        let profile = self.read_profile().await.map_err(rejected)?;
        let Some(scope) = scope else {
            return Ok(profile_snapshot(profile).map_err(rejected)?.snapshot);
        };
        current_workspace(kernel, scope)?;
        let repo = read_workspace(scope).await.map_err(rejected)?;
        let approval = store.workspace_config_approval(scope.id).await?;
        current_workspace(kernel, scope)?;
        workspace_snapshot(kernel.host(), &profile, repo, scope, approval, None)
            .map(|checked| checked.snapshot)
            .map_err(rejected)
    }

    pub(crate) async fn reload_profile(&self) -> Result<ConfigSnapshot> {
        let _permit = self.0.profile_reload.lock().await;
        let checked = self.read_profile().await.and_then(profile_snapshot);
        let mut slot = self.0.profile.borrow_mut();
        self.publish(&mut slot, None, checked)
    }

    pub(crate) async fn reload_workspace(
        &self,
        kernel: &KernelAuth,
        store: &StoreActor,
        scope: &WorkspaceRegistration,
        approve: Option<[u8; 32]>,
    ) -> Result<ConfigSnapshot> {
        current_workspace(kernel, scope)?;
        let _permit = self.begin_reload(scope.id)?;
        let profile = self.published(None).ok_or_else(unavailable)?;
        let result = read_workspace(scope).await;
        self.check_current(kernel, scope, profile.source)?;
        let checked = match result {
            Ok(repo) => {
                let approval = store.workspace_config_approval(scope.id).await?;
                self.check_current(kernel, scope, profile.source)?;
                workspace_snapshot(
                    kernel.host(),
                    &Checked {
                        config: profile.config.clone(),
                        digest: profile.source,
                    },
                    repo,
                    scope,
                    approval,
                    approve,
                )
            }
            Err(error) => Err(error),
        };
        if let Some(digest) = approve {
            let checked = checked.map_err(rejected)?;
            self.verify_review_inputs(kernel, scope, profile.source, digest)
                .await?;
            store
                .approve_workspace_config(WorkspaceConfigApproval {
                    workspace: scope.id,
                    generation: scope.generation,
                    digest,
                })
                .await?;
            self.verify_review_inputs(kernel, scope, profile.source, digest)
                .await?;
            let mut scopes = self.0.workspaces.borrow_mut();
            return self.publish(
                scopes.entry(scope.id).or_default(),
                Some(scope.id),
                Ok(checked),
            );
        }
        let mut workspaces = self.0.workspaces.borrow_mut();
        self.publish(
            workspaces.entry(scope.id).or_default(),
            Some(scope.id),
            checked,
        )
    }

    pub(crate) async fn poll(&self, kernel: &KernelAuth, store: &StoreActor) {
        let _ = self.reload_profile().await;
        let cursor = self.0.cursor.get();
        let mut scopes: Vec<_> = kernel.workspaces().collect();
        scopes.sort_unstable_by_key(|scope| scope.id);
        let next = scopes
            .iter()
            .find(|scope| cursor.is_none_or(|cursor| scope.id > cursor))
            .or_else(|| scopes.first());
        if let Some(scope) = next {
            self.0.cursor.set(Some(scope.id));
            let _ = self.reload_workspace(kernel, store, scope, None).await;
        }
    }

    fn begin_reload(&self, scope: WorkspaceId) -> Result<ReloadPermit<'_>> {
        if !self.0.loading.borrow_mut().insert(scope) {
            return Err(superseded());
        }
        Ok(ReloadPermit {
            loading: &self.0.loading,
            scope,
        })
    }

    fn published(&self, scope: Option<&WorkspaceRegistration>) -> Option<Rc<Published>> {
        match scope {
            None => self.0.profile.borrow().published.clone(),
            Some(scope) => self
                .0
                .workspaces
                .borrow()
                .get(&scope.id)?
                .published
                .as_ref()
                .filter(|published| published.workspace.as_ref() == Some(scope))
                .cloned(),
        }
    }

    async fn verify_review_inputs(
        &self,
        kernel: &KernelAuth,
        scope: &WorkspaceRegistration,
        profile: [u8; 32],
        digest: [u8; 32],
    ) -> Result<()> {
        let exact_profile = self.read_profile().await.map_err(rejected)?;
        let exact_repo = read_workspace(scope).await.map_err(rejected)?;
        if exact_profile.digest != profile
            || scope_digest(kernel.host(), profile, exact_repo.digest, scope) != digest
        {
            return Err(superseded());
        }
        self.check_current(kernel, scope, profile)
    }

    fn check_current(
        &self,
        kernel: &KernelAuth,
        scope: &WorkspaceRegistration,
        profile: [u8; 32],
    ) -> Result<()> {
        current_workspace(kernel, scope)?;
        if self
            .published(None)
            .is_none_or(|published| published.source != profile)
        {
            return Err(superseded());
        }
        Ok(())
    }

    fn publish(
        &self,
        slot: &mut Slot,
        workspace: Option<WorkspaceId>,
        checked: CheckedResult<Published>,
    ) -> Result<ConfigSnapshot> {
        match checked {
            Ok(checked) => {
                let healed = slot.diagnostic.take().is_some();
                let changed = slot
                    .published
                    .as_ref()
                    .is_none_or(|previous| previous.snapshot != checked.snapshot);
                if healed || changed {
                    let _ = self
                        .0
                        .events
                        .send(ConfigEvent::Snapshot(checked.snapshot.clone()));
                }
                let snapshot = checked.snapshot.clone();
                slot.published = Some(Rc::new(checked));
                Ok(snapshot)
            }
            Err(error) => {
                if slot.diagnostic.as_ref() != Some(&error) {
                    if let Some(snapshot) = slot
                        .published
                        .as_ref()
                        .and_then(|published| published.safe_snapshot.clone())
                    {
                        let _ = self.0.events.send(ConfigEvent::Snapshot(snapshot));
                    }
                    slot.diagnostic = Some(error.clone());
                    let _ = self.0.events.send(ConfigEvent::Diagnostic {
                        workspace,
                        diagnostic: error.clone(),
                    });
                }
                Err(rejected(error))
            }
        }
    }

    async fn read_profile(&self) -> CheckedResult<Checked> {
        let root = self.0.directory.clone();
        let identity = self.0.identity;
        tokio::task::spawn_blocking(move || {
            let (shared, local) = Layer::profile(&root, Some(identity)).map_err(config_io)?;
            let local = config_bytes(Some(&local))?;
            let shared = config_bytes(shared.as_ref())?;
            verify_config_root(&root, identity)?;
            let local = checked_source(local.as_deref().map(Vec::as_slice))?;
            let Some(shared) = shared else {
                return Ok(local);
            };
            let shared = checked_source(Some(&shared))?;
            let mut config = shared.config;
            config.policy = config
                .policy
                .restrict(&local.config.policy)
                .map_err(|error| diagnostic(&error.to_string()))?;
            override_actions(&mut config, &local.config);
            config.schema = local.config.schema.or(config.schema);
            config
                .validate()
                .map_err(|error| diagnostic(&error.to_string()))?;
            let digest = blake3::Hasher::new_derive_key("octoii/v1/layered-profile-config")
                .update(&shared.digest)
                .update(&local.digest)
                .finalize();
            Ok(Checked {
                config,
                digest: *digest.as_bytes(),
            })
        })
        .await
        .map_err(|_| diagnostic("configuration reader stopped"))?
    }
}

fn current_workspace(kernel: &KernelAuth, scope: &WorkspaceRegistration) -> Result<()> {
    if kernel.workspace(scope.id).as_ref() != Some(scope) {
        return Err(GateError::StaleWorkspace.into());
    }
    Ok(())
}

fn unavailable() -> DaemonError {
    GateError::InvalidRequest("no checked configuration is available for this scope".into()).into()
}

fn superseded() -> DaemonError {
    octoii_storage::StoreError::Transient {
        detail: "configuration or workspace changed during validation".into(),
    }
    .into()
}

pub(super) fn diagnostic(message: &str) -> ConfigDiagnostic {
    ConfigDiagnostic {
        message: message.into(),
        line: None,
        column: None,
    }
}

fn rejected(diagnostic: ConfigDiagnostic) -> DaemonError {
    GateError::InvalidRequest(diagnostic.message).into()
}

async fn read_workspace(scope: &WorkspaceRegistration) -> CheckedResult<Checked> {
    let scope = scope.clone();
    tokio::task::spawn_blocking(move || {
        let repo = Layer::workspace(&scope).map_err(config_io)?;
        let raw = config_bytes(repo.as_ref())?;
        verify_config_root(&scope.root, scope.identity)?;
        checked_source(raw.as_deref().map(Vec::as_slice))
    })
    .await
    .map_err(|_| diagnostic("configuration reader stopped"))?
}

fn config_bytes(layer: Option<&Layer>) -> CheckedResult<Option<zeroize::Zeroizing<Vec<u8>>>> {
    layer
        .map(|layer| layer.read(PROFILE_PATH, MAX_CONFIG_BYTES))
        .transpose()
        .map(Option::flatten)
        .map_err(config_io)
}

fn verify_config_root(root: &Path, expected: WorkspaceIdentity) -> CheckedResult<()> {
    if crate::platform::workspace::workspace_identity(root).map_err(config_io)? != expected {
        return Err(config_io(io::ErrorKind::PermissionDenied.into()));
    }
    Ok(())
}

fn config_io(error: io::Error) -> ConfigDiagnostic {
    diagnostic(match error.kind() {
        io::ErrorKind::InvalidData => "configuration exceeds its byte limit",
        io::ErrorKind::PermissionDenied => {
            "configuration path, ownership, or workspace identity is unsafe"
        }
        _ => "could not read the configuration",
    })
}

fn checked_source(raw: Option<&[u8]>) -> CheckedResult<Checked> {
    let mut digest = blake3::Hasher::new_derive_key("octoii/v1/config-source");
    let config = if let Some(raw) = raw {
        digest.update(&[1]);
        digest.update(raw);
        parse_checked(raw)?
    } else {
        digest.update(&[0]);
        OctoiiConfig::default()
    };
    Ok(Checked {
        config,
        digest: *digest.finalize().as_bytes(),
    })
}

fn scope_digest(
    host: HostId,
    profile: [u8; 32],
    repo: [u8; 32],
    scope: &WorkspaceRegistration,
) -> [u8; 32] {
    let mut digest = blake3::Hasher::new_derive_key("octoii/v1/workspace-config-review");
    digest.update(&host.0);
    digest.update(&profile);
    digest.update(&repo);
    digest.update(&scope.id.0);
    digest.update(&scope.generation.to_be_bytes());
    digest.update(&scope.identity.device.to_be_bytes());
    digest.update(&scope.identity.inode.to_be_bytes());
    digest.update(scope.root.as_os_str().as_encoded_bytes());
    *digest.finalize().as_bytes()
}

fn json(config: &OctoiiConfig) -> CheckedResult<String> {
    serde_json::to_string(config).map_err(|_| diagnostic("could not encode checked configuration"))
}

fn profile_snapshot(source: Checked) -> CheckedResult<Published> {
    let snapshot = ConfigSnapshot {
        workspace: None,
        digest: source.digest,
        effective_json: json(&source.config)?,
        pending: None,
    };
    Ok(Published {
        config: source.config,
        source: source.digest,
        profile_source: source.digest,
        workspace: None,
        snapshot,
        safe_snapshot: None,
    })
}

impl crate::exec::ProcManager {
    pub(crate) async fn config_request(
        &self,
        principal: &octoii_core::CallerPrincipal,
        request: octoii_protocol::config_rpc::ConfigRequest,
    ) -> Result<ConfigSnapshot> {
        use octoii_protocol::config_rpc::ConfigRequest;

        let scope = self.config_scope(principal, request.workspace())?;
        let state = self.state.clone();
        let config = &state.config;
        match request {
            ConfigRequest::Get { .. } => {
                let mut read_failed = false;
                if let Some(scope) = &scope {
                    config
                        .ensure_workspace(&self.kernel, &self.store, scope)
                        .await?;
                    if config
                        .published(Some(scope))
                        .is_some_and(|entry| entry.safe_snapshot.is_some())
                    {
                        read_failed = config
                            .reload_workspace(&self.kernel, &self.store, scope, None)
                            .await
                            .is_err();
                        current_workspace(&self.kernel, scope)?;
                    }
                }
                config.snapshot_after_read(scope.as_ref(), read_failed)
            }
            ConfigRequest::Check { .. } => {
                config
                    .check(&self.kernel, &self.store, scope.as_ref())
                    .await
            }
            ConfigRequest::Reload { .. } => match &scope {
                Some(scope) => {
                    config
                        .reload_workspace(&self.kernel, &self.store, scope, None)
                        .await
                }
                None => config.reload_profile().await,
            },
            ConfigRequest::ApproveWorkspace { digest, .. } => {
                state.ensure_writer()?;
                let scope = scope.as_ref().ok_or(GateError::UnknownWorkspace)?;
                state.ensure_workspace_writer(scope.id)?;
                config
                    .reload_workspace(&self.kernel, &self.store, scope, Some(digest))
                    .await
            }
        }
    }

    pub(crate) fn config_scope(
        &self,
        principal: &octoii_core::CallerPrincipal,
        workspace: Option<WorkspaceId>,
    ) -> Result<Option<WorkspaceRegistration>> {
        if !principal.is_human() {
            return Err(DaemonError::Unauthorized);
        }
        workspace
            .map(|id| {
                self.kernel
                    .workspace(id)
                    .ok_or_else(|| GateError::UnknownWorkspace.into())
            })
            .transpose()
    }
}

fn parse_checked(raw: &[u8]) -> CheckedResult<OctoiiConfig> {
    octoii_protocol::jsonc::parse_jsonc(raw).map_err(|error| ConfigDiagnostic {
        message: error.kind.to_string(),
        line: u32::try_from(error.line).ok().filter(|line| *line != 0),
        column: u32::try_from(error.column)
            .ok()
            .filter(|column| *column != 0),
    })
}

fn workspace_config(
    profile: &OctoiiConfig,
    repo: &OctoiiConfig,
) -> CheckedResult<(OctoiiConfig, OctoiiConfig)> {
    let mut config = profile.clone();
    config.policy = config
        .policy
        .restrict(&repo.policy)
        .map_err(|error| diagnostic(&error.to_string()))?;

    let mut activated = config.clone();
    override_actions(&mut activated, repo);
    activated
        .validate()
        .map_err(|error| diagnostic(&error.to_string()))?;

    Ok((config, activated))
}

fn override_actions(config: &mut OctoiiConfig, overlay: &OctoiiConfig) {
    config.mcp.extend(overlay.mcp.clone());
    let mut triggers: BTreeMap<_, _> = std::mem::take(&mut config.triggers)
        .into_iter()
        .map(|trigger| (trigger.id.clone(), trigger))
        .collect();
    triggers.extend(
        overlay
            .triggers
            .iter()
            .map(|trigger| (trigger.id.clone(), trigger.clone())),
    );
    config.triggers = triggers.into_values().collect();
}

fn has_actions(config: &OctoiiConfig) -> bool {
    !config.mcp.is_empty() || !config.triggers.is_empty()
}

fn approved_workspace(
    approval: Option<WorkspaceConfigApproval>,
    scope: &WorkspaceRegistration,
    digest: [u8; 32],
) -> bool {
    approval.is_some_and(|approval| {
        approval.workspace == scope.id
            && approval.generation == scope.generation
            && approval.digest == digest
    })
}

fn workspace_snapshot(
    host: HostId,
    profile: &Checked,
    repo: Checked,
    scope: &WorkspaceRegistration,
    approval: Option<WorkspaceConfigApproval>,
    approve: Option<[u8; 32]>,
) -> CheckedResult<Published> {
    let digest = scope_digest(host, profile.digest, repo.digest, scope);
    let (mut config, activated) = workspace_config(&profile.config, &repo.config)?;
    let has_actions = has_actions(&repo.config);
    if approve.is_some_and(|expected| !has_actions || expected != digest) {
        return Err(diagnostic(
            "workspace configuration review digest changed or has no pending actions",
        ));
    }
    let allowed =
        has_actions && (approved_workspace(approval, scope, digest) || approve == Some(digest));

    let pending = if has_actions && !allowed {
        Some(WorkspaceConfigReview {
            workspace: scope.id,
            digest,
            candidate_json: json(&repo.config)?,
        })
    } else {
        None
    };
    let safe_snapshot = if allowed {
        let safe = ConfigSnapshot {
            workspace: Some(scope.id),
            digest,
            effective_json: json(&config)?,
            pending: None,
        };
        config = activated;
        Some(safe)
    } else {
        None
    };
    let snapshot = ConfigSnapshot {
        workspace: Some(scope.id),
        digest,
        effective_json: json(&config)?,
        pending,
    };
    Ok(Published {
        workspace: Some(scope.clone()),
        config,
        source: repo.digest,
        profile_source: profile.digest,
        snapshot,
        safe_snapshot,
    })
}

#[cfg(test)]
mod tests;
