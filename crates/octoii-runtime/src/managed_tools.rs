//! Bind a human approval to the exact, host-specific Siphon command envelope.

use std::{collections::BTreeMap, future::poll_fn, path::Path, time::Duration};

use bytes::Bytes;
use octoii_core::{
    agent::{
        ApprovalIntent, ApprovalKind, ApprovalRequest, ManagedToolApproval, ToolEffectInput,
        ToolEffectOutput, ViewMutation,
    },
    routing::DeviceSelector,
    stream::{LiveEvent, LiveEventBus},
    view::{DurableView, ViewPayload, ViewTarget},
};
use octoii_ext_std::{
    ManagedProcessControl, OUTPUT_CREDIT, managed_shell_output, managed_status_json,
    write_terminal_input,
};
use serde_json::{Value, json};
use siphon_sandbox::remote::{
    ManagedExecError, ManagedExecutor, ManagedLaunch, ManagedResult, ManagedState, ManagedStatus,
    OutputStream, RemoteEffectKey, RemoteError, RemoteExecClient, RemoteFrame, RemoteOutputEvent,
    RemoteRequest, managed_action_digest,
};
use siphon_store::{DeviceId, Lease, ScopeId, SignedApproval};
use tokio::time::{Instant, MissedTickBehavior};

use crate::{
    Error, LocalProfile, RemoteWorkspace, Result,
    remote_exec::{ManagedTransport, checkout_action_digest},
    runner::ThreadRunner,
};

const SHELL_TOOL: &str = "shell.process";
const TERMINAL_TOOL: &str = "shell.terminal";
const POLL_INTERVAL: Duration = Duration::from_millis(50);
type Client = RemoteExecClient<ManagedTransport>;

enum Presentation {
    Shell(Duration),
    Terminal(Option<String>),
}

fn launch(
    root: &Path,
    tool: &str,
    arguments: &Value,
) -> Result<Option<(ManagedLaunch, Presentation)>> {
    Ok(match tool {
        SHELL_TOOL => octoii_ext_std::managed_shell_launch(root, arguments)?
            .map(|(launch, wait)| (launch, Presentation::Shell(wait))),
        TERMINAL_TOOL => octoii_ext_std::managed_terminal_launch(root, arguments)?
            .map(|(launch, title)| (launch, Presentation::Terminal(title))),
        _ => None,
    })
}

pub fn managed_idempotency_key(target: DeviceId, effect_id: [u8; 16]) -> [u8; 16] {
    let mut hash = blake3::Hasher::new_derive_key("octoii/v4/managed-host");
    hash.update(&target.0);
    hash.update(&effect_id);
    *hash.finalize().as_bytes().first_chunk().unwrap()
}

pub(crate) async fn approvals(
    profile: &LocalProfile,
    scope: ScopeId,
    lease: Lease,
    now_ms: u64,
    pending: &ApprovalRequest,
    intent: &ApprovalIntent,
) -> Result<BTreeMap<String, ManagedToolApproval>> {
    let ApprovalKind::ToolCalls(calls) = &pending.kind else {
        return Ok(BTreeMap::new());
    };
    let mut proofs = BTreeMap::new();
    for input in calls {
        if !matches!(input.call.name.as_str(), SHELL_TOOL | TERMINAL_TOOL)
            || !intent
                .tool_decision(&input.call.id)
                .is_some_and(|decision| decision.approves())
        {
            continue;
        }
        let DeviceSelector::WorkspaceHost(project) = &input.selector else {
            continue;
        };
        let (target, checkout) = profile.workspace_checkout(project).await?;
        if target == lease.owner {
            continue;
        }
        let Some((launch, _)) = launch(
            Path::new(&checkout.root_path),
            &input.call.name,
            &input.call.arguments,
        )?
        else {
            continue;
        };
        let material = serde_json::to_vec(&(scope.0, &pending.id, &input.call.id))?;
        let effect_id = *blake3::derive_key("octoii/v4/managed-effect", &material)
            .first_chunk()
            .unwrap();
        let key = RemoteEffectKey {
            scope_id: scope.0,
            effect_id,
            idempotency_key: managed_idempotency_key(target, effect_id),
            fencing_epoch: lease.epoch,
        };
        let workspace = profile.workspace(project).await?;
        let remote = profile.remote_workspace(scope, &workspace).await?;
        remote.sync_scope(profile).await?;
        let generation = remote.connect().await?.checkout_generation();
        let mut approval = SignedApproval {
            version: SignedApproval::VERSION,
            scope_id: scope,
            epoch: lease.epoch,
            effect_id,
            action_digest: checkout_action_digest(
                generation,
                managed_action_digest(&key, &launch)?,
            ),
            expires_at: now_ms
                .checked_add(5 * 60 * 1000)
                .ok_or(octoii_core::agent::ApprovalError::InvalidExpiration)?,
            writer: profile.device_id(),
            signature: [0; 64],
        };
        approval.sign(&profile.sync_signer())?;
        let frame = RemoteFrame::Request {
            id: 0,
            request: RemoteRequest::StartManaged {
                key,
                launch,
                approval: Bytes::from(approval.encode()?),
            },
        }
        .encode()?
        .to_vec();
        proofs.insert(input.call.id.clone(), ManagedToolApproval { target, frame });
    }
    Ok(proofs)
}

#[derive(Clone, Copy)]
pub(crate) enum ManagedDispatch {
    Start,
    Reconcile,
}

pub(crate) async fn dispatch(
    runner: &ThreadRunner,
    input: &ToolEffectInput,
    proof: &ManagedToolApproval,
    dispatch: ManagedDispatch,
) -> Result<ToolEffectOutput> {
    let DeviceSelector::WorkspaceHost(project) = &input.selector else {
        return Err(Error::UnsupportedTarget);
    };
    let (target, checkout) = runner.profile.workspace_checkout(project).await?;
    let Some((launch, presentation)) = launch(
        Path::new(&checkout.root_path),
        &input.call.name,
        &input.call.arguments,
    )?
    else {
        return Err(Error::UnsupportedTarget);
    };
    let frame = RemoteFrame::decode(Bytes::copy_from_slice(&proof.frame))?;
    let RemoteFrame::Request {
        request:
            RemoteRequest::StartManaged {
                key,
                launch: signed_launch,
                approval,
            },
        ..
    } = frame
    else {
        return Err(Error::UnsupportedTarget);
    };
    if target != proof.target
        || runner.remote_host != Some(target)
        || key.scope_id != runner.scope.id().0
        || key.idempotency_key != managed_idempotency_key(target, key.effect_id)
        || matches!(dispatch, ManagedDispatch::Start) && signed_launch != launch
    {
        return Err(Error::UnsupportedTarget);
    }
    let remote = workspace(runner, project).await?;
    let mut client = connect(&remote).await?;
    let status = match dispatch {
        ManagedDispatch::Start => match client.start(key, launch, approval).await {
            status @ (Ok(_) | Err(ManagedExecError::Remote(_))) => status,
            Err(start) => {
                client = connect(&remote).await?;
                match client.attach(key).await {
                    Ok(status) => Ok(status),
                    Err(recovery) => {
                        return Err(Error::Extension(format!(
                            "{start}. Reconciliation failed: {recovery}"
                        )));
                    }
                }
            }
        },
        ManagedDispatch::Reconcile => client.attach(key).await,
    }
    .map_err(managed_error)?;
    let id = resource_id(input.call.name.as_str(), key);
    match presentation {
        Presentation::Shell(wait) => {
            let status = stream_shell(&mut client, key, status, wait, &runner.live, &input.call.id)
                .await
                .map_err(managed_error)?;
            shell_result(&mut client, key, status, id, (0, 0))
                .await
                .map_err(managed_error)
        }
        Presentation::Terminal(title) => {
            let mut result = managed_status_json(&id, status);
            let (ManagedState::Running(process) | ManagedState::Exited { process, .. }) =
                status.state
            else {
                return Ok(ToolEffectOutput {
                    is_error: true,
                    result,
                    ..ToolEffectOutput::default()
                });
            };
            if let Err(error) = client
                .subscribe_output(key, OutputStream::Terminal, 0, 1, OUTPUT_CREDIT)
                .await
            {
                if matches!(status.state, ManagedState::Exited { .. })
                    && matches!(
                        error,
                        ManagedExecError::Remote(
                            RemoteError::IdentityConflict | RemoteError::Fenced { .. }
                        )
                    )
                {
                    return Ok(ToolEffectOutput {
                        result,
                        ..ToolEffectOutput::default()
                    });
                }
                return Err(managed_error(error));
            }
            let view = terminal_view(&id);
            result["view_id"] = json!(view);
            result["pid"] = json!(process.pid);
            let live = runner.live.clone();
            let terminal = id.clone();
            tokio::spawn(async move {
                if let Err(error) = drive_terminal(&remote, client, key, &terminal, &live).await {
                    live.publish(LiveEvent::ToolProgress {
                        call_id: terminal,
                        message: error.to_string(),
                    });
                }
            });
            Ok(ToolEffectOutput {
                result,
                views: vec![ViewMutation::Put(DurableView {
                    id: view,
                    title: title.unwrap_or_else(|| "Terminal".into()),
                    revision: 0,
                    open: true,
                    content: ViewPayload::Target(ViewTarget::Terminal { terminal: id }),
                })],
                ..ToolEffectOutput::default()
            })
        }
    }
}

async fn workspace(runner: &ThreadRunner, project: &str) -> Result<RemoteWorkspace> {
    let workspace = runner.profile.workspace(project).await?;
    let remote = runner
        .profile
        .remote_workspace(runner.scope.id(), &workspace)
        .await?;
    remote.sync_scope(&runner.profile).await?;
    Ok(remote)
}

async fn connect(remote: &RemoteWorkspace) -> Result<Client> {
    Ok(remote.connect().await?.managed().await?)
}

fn managed_error(error: ManagedExecError) -> Error {
    Error::Extension(error.to_string())
}

fn resource_id(tool: &str, key: RemoteEffectKey) -> String {
    let kind = if tool == SHELL_TOOL {
        "shell"
    } else {
        "terminal"
    };
    format!(
        "{kind}-{}-{}",
        hex::encode(key.effect_id),
        key.fencing_epoch
    )
}

fn terminal_view(terminal: &str) -> String {
    format!("view-{}", terminal.trim_start_matches("terminal-"))
}

fn parse_key(id: &str, tool: &str, scope: ScopeId, host: DeviceId) -> Result<RemoteEffectKey> {
    let prefix = if tool == SHELL_TOOL {
        "shell-"
    } else {
        "terminal-"
    };
    let (effect, epoch) = id
        .strip_prefix(prefix)
        .and_then(|id| id.split_once('-'))
        .ok_or(Error::UnsupportedTarget)?;
    let mut effect_id = [0; 16];
    hex::decode_to_slice(effect, &mut effect_id).map_err(|_| Error::UnsupportedTarget)?;
    let fencing_epoch = epoch.parse().map_err(|_| Error::UnsupportedTarget)?;
    Ok(RemoteEffectKey {
        scope_id: scope.0,
        effect_id,
        idempotency_key: managed_idempotency_key(host, effect_id),
        fencing_epoch,
    })
}

pub(crate) async fn control(
    runner: &ThreadRunner,
    input: &ToolEffectInput,
) -> Result<Option<ToolEffectOutput>> {
    use ManagedProcessControl::*;
    let (Some(host), DeviceSelector::WorkspaceHost(project)) =
        (runner.remote_host, &input.selector)
    else {
        return Ok(None);
    };
    let Some((id, operation)) =
        octoii_ext_std::managed_process_control(&input.call.name, &input.call.arguments)?
    else {
        return Ok(None);
    };
    let key = parse_key(&id, &input.call.name, runner.scope.id(), host)?;
    let remote = workspace(runner, project).await?;
    let mut client = connect(&remote).await?;
    let status = client.attach(key).await.map_err(managed_error)?;
    let result = match operation {
        ShellStatus { stdout, stderr } => {
            shell_result(&mut client, key, status, id, (stdout, stderr)).await
        }
        ShellCancel { stdout, stderr } => {
            let status = reap(&mut client, key, status)
                .await
                .map_err(managed_error)?;
            shell_result(&mut client, key, status, id, (stdout, stderr)).await
        }
        TerminalStatus => Ok(ToolEffectOutput {
            result: managed_status_json(&id, status),
            ..ToolEffectOutput::default()
        }),
        TerminalWrite(data) => {
            let bytes = write_terminal_input(&mut client, key, data.into())
                .await
                .map_err(managed_error)?;
            Ok(ToolEffectOutput {
                result: json!({ "id": id, "bytes": bytes }),
                ..ToolEffectOutput::default()
            })
        }
        TerminalResize(size) => {
            client.resize(key, size).await.map_err(managed_error)?;
            Ok(ToolEffectOutput {
                result: json!({ "id": id, "rows": size.rows, "cols": size.cols }),
                ..ToolEffectOutput::default()
            })
        }
        TerminalClose => {
            let status = reap(&mut client, key, status)
                .await
                .map_err(managed_error)?;
            let view = terminal_view(&id);
            let mut result = managed_status_json(&id, status);
            result["view_id"] = json!(view);
            Ok(ToolEffectOutput {
                result,
                views: vec![ViewMutation::Close(view)],
                ..ToolEffectOutput::default()
            })
        }
    };
    result.map(Some).map_err(managed_error)
}

async fn reap(
    client: &mut Client,
    key: RemoteEffectKey,
    status: ManagedStatus,
) -> ManagedResult<ManagedStatus> {
    match status.state {
        ManagedState::Running(process) | ManagedState::Orphaned(process) => {
            client.reap(key, process).await
        }
        _ => Ok(status),
    }
}

async fn stream_shell(
    client: &mut Client,
    key: RemoteEffectKey,
    mut status: ManagedStatus,
    wait: Duration,
    live: &LiveEventBus,
    call_id: &str,
) -> ManagedResult<ManagedStatus> {
    if !matches!(status.state, ManagedState::Running(_)) || wait.is_zero() {
        return Ok(status);
    }
    for (subscription, stream) in [(1, OutputStream::Stdout), (2, OutputStream::Stderr)] {
        client
            .subscribe_output(key, stream, 0, subscription, OUTPUT_CREDIT)
            .await?;
    }
    let deadline = Instant::now() + wait;
    let mut interval = tokio::time::interval_at(Instant::now() + POLL_INTERVAL, POLL_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => return Ok(status),
            _ = interval.tick() => {
                status = client.poll(key).await?;
                if !matches!(status.state, ManagedState::Running(_)) {
                    return Ok(status);
                }
            }
            output = poll_fn(|cx| client.poll_output(cx)) => {
                let output = output?;
                let chunk = match output.event {
                    RemoteOutputEvent::Chunk(chunk) => chunk,
                    RemoteOutputEvent::Error(error) => return Err(ManagedExecError::Remote(error)),
                };
                if !chunk.data.is_empty() {
                    live.publish(LiveEvent::ToolProgress {
                        call_id: call_id.to_owned(), message: String::from_utf8_lossy(&chunk.data).into_owned(),
                    });
                    if !chunk.eof {
                        grant_output(client, output.subscription, chunk.data.len() as u64).await?;
                    }
                }
            }
        }
    }
}

async fn drive_terminal(
    remote: &RemoteWorkspace,
    mut client: Client,
    key: RemoteEffectKey,
    terminal: &str,
    live: &LiveEventBus,
) -> Result<()> {
    let mut cursor = 0;
    match stream_terminal(&mut client, terminal, live, &mut cursor).await {
        Ok(()) => Ok(()),
        Err(ManagedExecError::CodecOrTransport(_)) => {
            // A replacement stream resumes at the last chunk delivered to the
            // UI. Attach reconciles the original process without replaying it.
            let mut client = connect(remote).await?;
            client.attach(key).await.map_err(managed_error)?;
            client
                .subscribe_output(key, OutputStream::Terminal, cursor, 1, OUTPUT_CREDIT)
                .await
                .map_err(managed_error)?;
            stream_terminal(&mut client, terminal, live, &mut cursor)
                .await
                .map_err(managed_error)
        }
        Err(error) => Err(managed_error(error)),
    }
}

async fn stream_terminal(
    client: &mut Client,
    terminal: &str,
    live: &LiveEventBus,
    cursor: &mut u64,
) -> ManagedResult<()> {
    loop {
        let output = poll_fn(|cx| client.poll_output(cx)).await?;
        let chunk = match output.event {
            RemoteOutputEvent::Chunk(chunk)
                if output.subscription == 1
                    && chunk.stream == OutputStream::Terminal
                    && chunk.offset == (*cursor).max(chunk.base_offset) =>
            {
                chunk
            }
            RemoteOutputEvent::Error(error) => return Err(ManagedExecError::Remote(error)),
            _ => return Err(ManagedExecError::UnexpectedResponse),
        };
        *cursor = chunk.next_offset;
        let credit = chunk.data.len() as u64;
        if credit > 0 {
            live.publish(LiveEvent::TerminalChunk {
                terminal: terminal.to_owned(),
                offset: chunk.offset,
                data: chunk.data.to_vec(),
            });
        }
        if chunk.eof {
            return Ok(());
        }
        if credit > 0 {
            grant_output(client, output.subscription, credit).await?;
        }
    }
}

async fn grant_output(client: &mut Client, subscription: u64, credit: u64) -> ManagedResult<()> {
    match client.grant_output(subscription, credit).await {
        Err(ManagedExecError::Remote(RemoteError::UnknownEffect)) => Ok(()),
        result => result,
    }
}

async fn shell_result(
    client: &mut Client,
    key: RemoteEffectKey,
    status: ManagedStatus,
    id: String,
    cursors: (u64, u64),
) -> ManagedResult<ToolEffectOutput> {
    let mut result = managed_shell_output(client, key, &id, status, cursors).await?;
    result["managed_effect"] = json!(hex::encode(key.effect_id));
    let is_error = match status.state {
        ManagedState::Exited { exit, .. } => exit.code != Some(0),
        ManagedState::Running(_) | ManagedState::Reaped(_) => false,
        _ => true,
    };
    Ok(ToolEffectOutput {
        result,
        is_error,
        ..ToolEffectOutput::default()
    })
}
