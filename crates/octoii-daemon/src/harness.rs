//! Host-local account loading and provider protocol lowering.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    rc::Rc,
};

use async_trait::async_trait;
use octoii_core::{
    catalog::{HarnessCapability, HarnessInstanceDescriptor},
    driver::HarnessDriverKind,
    harness::{HarnessActivity, HarnessInteraction, HarnessInteractionKind},
    permissions::Mode,
    schema::{Audience, ThreadMeta},
    secrets::Redacted,
};
use octoii_harness_acp::{AcpAdapter, AcpLaunch, AcpProvider};
use octoii_harness_claude::ClaudeAdapter;
use octoii_harness_codex::CodexAdapter;
use octoii_harness_core::{
    AccountStatus, CanonicalTurnEvent, Control, ControlRequest, HarnessAdapter, HarnessControl,
    HarnessError, InteractionResolution, McpStdio, NativeInteraction, OpenSession,
    SessionContinuation, StartTurn, TurnCorrelation, TurnEventKind,
};
use octoii_harness_plugin::HarnessManifest;
use octoii_runtime::harness::{
    CorrelatedHarnessEvent, HarnessConnection, HarnessDispatchError, HarnessEvent, HarnessHost,
    HarnessTurn,
};
use serde::Deserialize;
use serde_json::Value;
use siphon_store::ScopeId;

use crate::{
    Error, LocalProfile, Result,
    codemode::{CodeModeLease, CodemodeTokens},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountConfig {
    executable: Option<PathBuf>,
    acp_provider: Option<String>,
    plugin: Option<String>,
    #[serde(default)]
    credential_files: Vec<String>,
    #[serde(default)]
    secret_refs: BTreeMap<String, String>,
    default_mode: Option<String>,
    plan_mode: Option<String>,
}

pub(crate) struct ProviderHost {
    config: AccountConfig,
    descriptor: HarnessInstanceDescriptor,
    root: PathBuf,
    profile_dir: PathBuf,
    environment: BTreeMap<OsString, Redacted<String>>,
    permission_mode: String,
    model: Option<String>,
    mcp: Option<CodeMode>,
}

struct CodeMode {
    tokens: Rc<CodemodeTokens>,
    thread: String,
    scope: ScopeId,
}

impl ProviderHost {
    pub(crate) async fn load(
        profile: &LocalProfile,
        metadata: &ThreadMeta,
        descriptor: &HarnessInstanceDescriptor,
        tokens: Option<Rc<CodemodeTokens>>,
    ) -> Result<Self> {
        if descriptor.identity.host != profile.device_id() {
            return Err(Error::InvalidService(
                "account belongs to another execution host",
            ));
        }
        let root = profile.directory().to_path_buf();
        let (config, profile_dir) = registered_account(
            &root,
            descriptor.identity.driver,
            &descriptor.identity.instance_id,
        )?;
        let mut environment = BTreeMap::new();
        for (name, secret) in &config.secret_refs {
            let value = profile.secret(secret).await?.ok_or(Error::InvalidService(
                "configured external account credential is unavailable",
            ))?;
            environment.insert(OsString::from(name), value.value);
        }
        if config.credential_files.is_empty() && environment.is_empty() {
            return Err(Error::InvalidService(
                "external account requires a locally verified credential",
            ));
        }
        verify_credentials(&profile_dir, &config.credential_files)?;
        let mode = if metadata.audience == Audience::Explorer {
            Mode::Plan
        } else {
            metadata.mode
        };
        let permission_mode = match (descriptor.identity.driver, mode) {
            (HarnessDriverKind::Codex, Mode::Plan) => "read-only",
            (HarnessDriverKind::Codex, Mode::Default) => "workspace-write",
            (HarnessDriverKind::Claude, Mode::Plan) => "plan",
            (HarnessDriverKind::Claude, Mode::Default) => "default",
            (HarnessDriverKind::Acp, Mode::Plan) => {
                config
                    .plan_mode
                    .as_deref()
                    .ok_or(crate::Error::InvalidService(
                        "external provider has no configured plan mode",
                    ))?
            }
            (HarnessDriverKind::Acp, Mode::Default) => {
                config
                    .default_mode
                    .as_deref()
                    .ok_or(crate::Error::InvalidService(
                        "external provider has no configured default mode",
                    ))?
            }
            _ => {
                return Err(Error::InvalidService(
                    "bound provider has no equivalent Octoii permission mode",
                ));
            }
        }
        .to_owned();
        let mcp = match tokens {
            Some(tokens) => Some(CodeMode {
                tokens,
                thread: metadata.thread_id.clone(),
                scope: profile.thread(&metadata.thread_id).await?.scope_id,
            }),
            None => None,
        };
        Ok(Self {
            config,
            descriptor: descriptor.clone(),
            root,
            profile_dir,
            environment,
            permission_mode,
            model: (!metadata.model.trim().is_empty()).then(|| metadata.model.clone()),
            mcp,
        })
    }

    fn mcp_servers(&self) -> Result<(Vec<McpStdio>, Option<CodeModeLease>)> {
        let Some(mcp) = &self.mcp else {
            return Ok((Vec::new(), None));
        };
        let (token, lease) = mcp
            .tokens
            .issue(&mcp.thread, mcp.scope, &self.descriptor.identity)?;
        let token = Redacted::new(token);
        let server = McpStdio {
            name: "octoii".into(),
            command: std::env::current_exe()?,
            args: vec![
                "--data-dir".into(),
                self.root
                    .to_str()
                    .ok_or(Error::InvalidService(
                        "local data directory must be valid UTF-8",
                    ))?
                    .into(),
                "exec".into(),
                "--mcp".into(),
            ],
            environment: BTreeMap::from([(
                "OCTOII_CODEMODE_TOKEN".into(),
                token.with(Clone::clone),
            )]),
        };
        Ok((vec![server], Some(lease)))
    }
}

#[derive(Clone, Copy)]
enum PathKind {
    Directory,
    File,
}

fn private_path(path: &Path, kind: PathKind) -> Result<PathBuf> {
    let metadata = path.symlink_metadata()?;
    let correct_kind = match kind {
        PathKind::Directory => metadata.is_dir(),
        PathKind::File => metadata.is_file(),
    };
    if !correct_kind
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(Error::InvalidService(
            "external account registration and credentials must be private to the host user",
        ));
    }
    Ok(path.canonicalize()?)
}

fn registered_account(
    root: &Path,
    driver: HarnessDriverKind,
    id: &str,
) -> Result<(AccountConfig, PathBuf)> {
    if id.is_empty()
        || id.len() > 128
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch))
    {
        return Err(Error::InvalidService(
            "invalid external account instance ID",
        ));
    }
    let path = root.join("harness").join(driver.as_str()).join(id);
    let profile = path.join("profile");
    let config = path.join("instance.json");
    if private_path(&path, PathKind::Directory)? != path
        || private_path(&profile, PathKind::Directory)? != profile
        || private_path(&config, PathKind::File)? != config
    {
        return Err(Error::InvalidService(
            "external account registration and profile must be host-local",
        ));
    }
    Ok((serde_json::from_slice(&fs::read(config)?)?, profile))
}

fn verify_credentials(profile: &Path, files: &[String]) -> Result<()> {
    for file in files {
        let mut parts = Path::new(file).components();
        if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
            return Err(Error::InvalidService(
                "external credential must be a profile-local file",
            ));
        }
        let path = profile.join(file);
        if private_path(&path, PathKind::File)? != path
            || fs::File::open(&path)?.metadata()?.len() == 0
        {
            return Err(Error::InvalidService(
                "external account credentials are unavailable",
            ));
        }
    }
    Ok(())
}

pub(crate) fn direct_account(
    root: &Path,
    driver: HarnessDriverKind,
    id: &str,
) -> Result<(PathBuf, PathBuf)> {
    let (config, profile) = registered_account(root, driver, id)?;
    if config.credential_files.is_empty() || !config.secret_refs.is_empty() {
        return Err(Error::InvalidService(
            "Direct requires a private file-backed account",
        ));
    }
    verify_credentials(&profile, &config.credential_files)?;
    let executable =
        config
            .executable
            .filter(|path| path.is_absolute())
            .ok_or(Error::InvalidService(
                "Direct requires a registered absolute executable path",
            ))?;
    Ok((executable.canonicalize()?, profile))
}

#[async_trait(?Send)]
impl HarnessHost for ProviderHost {
    async fn connect(&self, cwd: &Path) -> Result<Rc<dyn HarnessConnection>> {
        let allowed = self
            .environment
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    value.with(|value| OsString::from(value.as_str())),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let executable = || -> Result<PathBuf> {
            let executable = self
                .config
                .executable
                .as_ref()
                .filter(|path| path.is_absolute())
                .ok_or(Error::InvalidService(
                    "external provider requires a registered absolute executable path",
                ))?;
            Ok(executable.canonicalize()?)
        };
        let adapter: Box<dyn HarnessAdapter> = match self.descriptor.identity.driver {
            HarnessDriverKind::Codex => Box::new(
                CodexAdapter::new(
                    executable()?,
                    &self.profile_dir,
                    AccountStatus::Ready,
                    allowed,
                )
                .map_err(extension)?,
            ),
            HarnessDriverKind::Claude => Box::new(
                ClaudeAdapter::new(
                    executable()?,
                    &self.profile_dir,
                    AccountStatus::Ready,
                    allowed,
                )
                .map_err(extension)?,
            ),
            HarnessDriverKind::Acp => {
                let launch = AcpLaunch {
                    profile_dir: self.profile_dir.clone(),
                    cwd: cwd.to_path_buf(),
                    account: AccountStatus::Ready,
                    allowed_environment: allowed,
                };
                match (&self.config.acp_provider, &self.config.plugin) {
                    (Some(provider), None) => {
                        let dialect = AcpProvider::ALL
                            .into_iter()
                            .map(AcpProvider::dialect)
                            .find(|dialect| dialect.id() == provider)
                            .ok_or(Error::InvalidService("unknown configured ACP provider"))?;
                        Box::new(
                            AcpAdapter::launch(dialect.with_executable(executable()?), launch)
                                .await
                                .map_err(extension)?,
                        )
                    }
                    (None, Some(id)) => {
                        let manifest = HarnessManifest::load(&self.root, id).map_err(extension)?;
                        Box::new(manifest.launch(launch).await.map_err(extension)?)
                    }
                    _ => {
                        return Err(Error::InvalidService(
                            "select one ACP provider or plugin for the registered account",
                        ));
                    }
                }
            }
        };
        adapter
            .capabilities()
            .require_permission_mode(&self.permission_mode)
            .map_err(extension)?;
        let (mcp_servers, lease) = self.mcp_servers()?;
        Ok(Rc::new(Connection {
            adapter,
            descriptor: self.descriptor.clone(),
            model: self.model.clone(),
            permission_mode: self.permission_mode.clone(),
            mcp_servers,
            _code_mode_lease: lease,
        }))
    }
}

struct Connection {
    _code_mode_lease: Option<CodeModeLease>,
    adapter: Box<dyn HarnessAdapter>,
    descriptor: HarnessInstanceDescriptor,
    permission_mode: String,
    model: Option<String>,
    mcp_servers: Vec<McpStdio>,
}

#[async_trait(?Send)]
impl HarnessConnection for Connection {
    async fn open(&self, cwd: &Path, resume: Option<&str>) -> Result<String> {
        let continuation = match resume {
            Some(provider_handle) => {
                if !self
                    .descriptor
                    .capabilities
                    .contains(&HarnessCapability::Resume)
                {
                    return Err(Error::InvalidService(
                        "external account has no registered resume capability",
                    ));
                }
                SessionContinuation::Resume {
                    provider_handle: provider_handle.into(),
                }
            }
            None => SessionContinuation::Create,
        };
        self.adapter
            .open_session(OpenSession {
                cwd: cwd.to_path_buf(),
                continuation,
                model: self.model.clone(),
                permission_mode: Some(self.permission_mode.clone()),
                mcp_servers: self.mcp_servers.clone(),
            })
            .await
            .map_err(extension)
    }

    async fn start(
        &self,
        turn: &HarnessTurn,
        prompt: String,
    ) -> std::result::Result<(), HarnessDispatchError> {
        self.adapter
            .start_turn(StartTurn {
                correlation: correlation(turn),
                prompt,
            })
            .await
            .map_err(dispatch_error)
    }

    async fn event(
        &self,
    ) -> std::result::Result<Option<CorrelatedHarnessEvent>, HarnessDispatchError> {
        while let Some(event) = self.adapter.next_event().await.map_err(dispatch_error)? {
            if let Some(event) = self.translate(event)? {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    async fn resolve(
        &self,
        turn: &HarnessTurn,
        interaction: &HarnessInteraction,
        response: Value,
    ) -> std::result::Result<(), HarnessDispatchError> {
        self.adapter
            .resolve_interaction(InteractionResolution {
                correlation: correlation(turn),
                request_id: interaction.request_id.clone(),
                response,
            })
            .await
            .map_err(interaction_dispatch_error)
    }

    async fn interrupt(&self, turn: &HarnessTurn) -> std::result::Result<(), HarnessDispatchError> {
        self.adapter
            .control(ControlRequest {
                correlation: correlation(turn),
                control: Control::Interrupt,
            })
            .await
            .map_err(dispatch_error)
    }

    async fn steer(
        &self,
        turn: &HarnessTurn,
        prompt: String,
    ) -> std::result::Result<(), HarnessDispatchError> {
        if !self
            .descriptor
            .capabilities
            .contains(&HarnessCapability::Steer)
            || !self
                .adapter
                .capabilities()
                .controls
                .contains(&HarnessControl::Steer)
        {
            return Err(HarnessDispatchError::Rejected(
                "provider does not support in-session steering".into(),
            ));
        }
        self.adapter
            .control(ControlRequest {
                correlation: correlation(turn),
                control: Control::Steer { prompt },
            })
            .await
            .map_err(dispatch_error)
    }
}

impl Connection {
    fn translate(
        &self,
        event: CanonicalTurnEvent,
    ) -> std::result::Result<Option<CorrelatedHarnessEvent>, HarnessDispatchError> {
        let CanonicalTurnEvent { correlation, kind } = event;
        let interaction = |kind, request_id, payload| {
            HarnessEvent::Interaction(HarnessInteraction {
                provider_handle: correlation.provider_handle.clone(),
                kind,
                request_id,
                payload,
            })
        };
        let event = match kind {
            TurnEventKind::TextDelta { text } => HarnessEvent::Text(text),
            TurnEventKind::ThoughtDelta { text } => HarnessEvent::Reasoning(text),
            TurnEventKind::ToolCall {
                request_id,
                name,
                input,
            } => HarnessEvent::Activity(HarnessActivity::ToolCall {
                request_id,
                name,
                input,
            }),
            TurnEventKind::ToolUpdate {
                request_id,
                status,
                output,
            } => HarnessEvent::Activity(HarnessActivity::ToolUpdate {
                request_id,
                status,
                output,
            }),
            TurnEventKind::Question {
                request_id,
                payload,
            } => {
                self.require_interaction(
                    HarnessCapability::Questions,
                    NativeInteraction::Question,
                )?;
                interaction(HarnessInteractionKind::Question, request_id, payload)
            }
            TurnEventKind::Approval {
                request_id,
                payload,
            } => {
                self.require_interaction(
                    HarnessCapability::ApprovalRequests,
                    NativeInteraction::Approval,
                )?;
                interaction(HarnessInteractionKind::Approval, request_id, payload)
            }
            TurnEventKind::StepList {
                request_id,
                payload,
            } => {
                self.require_interaction(
                    HarnessCapability::StepLists,
                    NativeInteraction::StepList,
                )?;
                HarnessEvent::Activity(HarnessActivity::StepList {
                    request_id,
                    payload,
                })
            }
            TurnEventKind::Exploration {
                request_id,
                payload,
            } => {
                self.require_interaction(
                    HarnessCapability::Exploration,
                    NativeInteraction::Exploration,
                )?;
                HarnessEvent::Activity(HarnessActivity::Exploration {
                    request_id,
                    payload,
                })
            }
            TurnEventKind::ProviderHandle { provider_handle }
                if provider_handle == correlation.provider_handle =>
            {
                return Ok(None);
            }
            TurnEventKind::ProviderHandle { .. } => {
                HarnessEvent::Unknown("provider changed its handle during a turn".into())
            }
            TurnEventKind::Completed => HarnessEvent::Completed,
            TurnEventKind::Cancelled => HarnessEvent::Cancelled,
            TurnEventKind::Failed { message } => HarnessEvent::Failed(message),
            TurnEventKind::Unknown { message } => HarnessEvent::Unknown(message),
        };
        Ok(Some(CorrelatedHarnessEvent {
            turn: HarnessTurn {
                provider_handle: correlation.provider_handle,
                logical_turn_id: correlation.logical_turn_id,
            },
            event,
        }))
    }

    fn require_interaction(
        &self,
        declared: HarnessCapability,
        negotiated: NativeInteraction,
    ) -> std::result::Result<(), HarnessDispatchError> {
        if !self.descriptor.capabilities.contains(&declared)
            || !self
                .adapter
                .capabilities()
                .interactions
                .contains(&negotiated)
        {
            return Err(HarnessDispatchError::Unknown(
                "provider requested an unnegotiated native interaction".into(),
            ));
        }
        Ok(())
    }
}

fn correlation(turn: &HarnessTurn) -> TurnCorrelation {
    TurnCorrelation {
        provider_handle: turn.provider_handle.clone(),
        logical_turn_id: turn.logical_turn_id.clone(),
    }
}

fn extension(error: HarnessError) -> Error {
    Error::Extension(error.to_string())
}

fn dispatch_error(error: HarnessError) -> HarnessDispatchError {
    match error {
        HarnessError::Unknown(_) | HarnessError::Process(_) => {
            HarnessDispatchError::Unknown(error.to_string())
        }
        _ => HarnessDispatchError::Rejected(error.to_string()),
    }
}

fn interaction_dispatch_error(error: HarnessError) -> HarnessDispatchError {
    match error {
        HarnessError::Unavailable(_) => HarnessDispatchError::Unknown(error.to_string()),
        _ => dispatch_error(error),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[tokio::test]
    async fn acp_provider_streams_through_the_stable_protocol() {
        let workspace = tempfile::tempdir().unwrap();
        let executable = workspace.path().join("agy-fixture");
        let profile_dir = workspace.path().join("profile");
        fs::create_dir(&profile_dir).unwrap();
        let python = std::process::Command::new("python3")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .unwrap();
        assert!(python.status.success());
        // Resolve the interpreter before the fixture gets an isolated HOME.
        let python = String::from_utf8(python.stdout).unwrap();
        let python = python.trim().replace('\'', "'\\''");
        fs::write(
            &executable,
            format!("#!/bin/sh\nexec '{python}' -u \"$0.py\" \"$@\"\n"),
        )
        .unwrap();
        fs::write(
            executable.with_extension("py"),
            r#"import json
import sys

def send(**message):
    print(json.dumps(dict(jsonrpc="2.0", **message)), flush=True)

for line in sys.stdin:
    request = json.loads(line)
    params = request["params"]
    method = request["method"]
    if method == "initialize":
        assert params["protocolVersion"] == 1
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True},
                  "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.18"}}
    elif method == "session/new":
        result = {"sessionId": "session-1", "configOptions": [
            {"id": "permission", "name": "Mode", "category": "mode", "type": "select",
             "currentValue": "default", "options": [{"value": "default", "name": "Default"}]}]}
    elif method == "session/prompt":
        assert params["sessionId"] == "session-1"
        send(method="session/update", params={"sessionId": "session-1", "update":
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ready"}}})
        result = {"stopReason": "end_turn"}
    else:
        raise AssertionError(method)
    send(id=request["id"], result=result)
"#,
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let host = ProviderHost {
            config: AccountConfig {
                executable: Some(executable),
                acp_provider: Some("agy".into()),
                plugin: None,
                credential_files: Vec::new(),
                secret_refs: BTreeMap::new(),
                default_mode: Some("default".into()),
                plan_mode: None,
            },
            descriptor: HarnessInstanceDescriptor {
                identity: octoii_core::driver::HarnessInstanceRef {
                    driver: HarnessDriverKind::Acp,
                    host: siphon_store::DeviceId([0; 32]),
                    instance_id: "fixture".into(),
                },
                name: "Antigravity fixture".into(),
                notes: String::new(),
                capabilities: [HarnessCapability::Resume].into(),
            },
            root: workspace.path().to_owned(),
            profile_dir,
            environment: BTreeMap::new(),
            permission_mode: "default".into(),
            model: None,
            mcp: None,
        };
        let connection = host.connect(workspace.path()).await.unwrap();
        let turn = HarnessTurn {
            provider_handle: connection.open(workspace.path(), None).await.unwrap(),
            logical_turn_id: "fixture-turn".into(),
        };
        connection
            .start(&turn, "fixture prompt".into())
            .await
            .unwrap();
        let next = || async {
            tokio::time::timeout(std::time::Duration::from_secs(5), connection.event())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        };
        let chunk = next().await;
        assert_eq!(chunk.turn, turn);
        assert!(matches!(chunk.event, HarnessEvent::Text(text) if text == "ready"));
        let end = next().await;
        assert_eq!(end.turn, turn);
        assert!(matches!(end.event, HarnessEvent::Completed));
    }

    #[test]
    fn unavailable_interactions_cannot_be_offered_again() {
        let unavailable = || HarnessError::Unavailable("provider withdrew the prompt".into());
        assert!(matches!(
            interaction_dispatch_error(unavailable()),
            HarnessDispatchError::Unknown(_)
        ));
        assert!(matches!(
            dispatch_error(unavailable()),
            HarnessDispatchError::Rejected(_)
        ));
        assert!(matches!(
            interaction_dispatch_error(HarnessError::Protocol("invalid answer format".into())),
            HarnessDispatchError::Rejected(_)
        ));
    }

    #[test]
    fn isolated_accounts_reject_public_and_aliased_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let credential = directory.path().join("credential.json");
        fs::write(&credential, b"fixture").unwrap();
        fs::set_permissions(&credential, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(private_path(&credential, PathKind::File).is_err());

        fs::set_permissions(&credential, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            private_path(&credential, PathKind::File).unwrap(),
            credential.canonicalize().unwrap()
        );
        let alias = directory.path().join("alias.json");
        symlink(credential, &alias).unwrap();
        assert!(private_path(&alias, PathKind::File).is_err());
    }
}
