//! Bind a human approval to the exact, host-specific Siphon command envelope.

use std::{collections::BTreeMap, path::Path};

use bytes::Bytes;
use octoii_core::{
    agent::{
        ApprovalDecision, ApprovalKind, ApprovalRequest, ManagedToolApproval, ToolEffectInput,
        ToolEffectOutput,
    },
    routing::DeviceSelector,
};
use serde_json::json;
use siphon_sandbox::remote::{
    ManagedStatus, RemoteEffectKey, RemoteFrame, RemoteRequest, managed_action_digest,
};
use siphon_store::{DeviceId, Lease, ScopeId, SignedApproval};

use crate::{Error, LocalProfile, Result, runner::ThreadRunner};

const SHELL_TOOL: &str = "shell.process";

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
    decision: ApprovalDecision,
) -> Result<BTreeMap<String, ManagedToolApproval>> {
    let ApprovalKind::ToolCalls(calls) = &pending.kind else {
        return Ok(BTreeMap::new());
    };
    if decision == ApprovalDecision::Deny {
        return Ok(BTreeMap::new());
    }
    let mut proofs = BTreeMap::new();
    for input in calls.iter().filter(|input| input.call.name == SHELL_TOOL) {
        let DeviceSelector::WorkspaceHost(project) = &input.selector else {
            continue;
        };
        let (target, checkout) = profile.workspace_checkout(project).await?;
        if target == lease.owner {
            continue;
        }
        let Some((command, _)) = octoii_ext_std::managed_shell_command(
            Path::new(&checkout.root_path),
            &input.call.arguments,
        )
        .map_err(|error| Error::Extension(error.to_string()))?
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
        let mut approval = SignedApproval {
            version: SignedApproval::VERSION,
            scope_id: scope,
            epoch: lease.epoch,
            effect_id,
            action_digest: managed_action_digest(&key, &command)?,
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
                command,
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
    let Some((command, wait)) = octoii_ext_std::managed_shell_command(
        Path::new(&checkout.root_path),
        &input.call.arguments,
    )
    .map_err(|error| Error::Extension(error.to_string()))?
    else {
        return Err(Error::UnsupportedTarget);
    };
    let frame = RemoteFrame::decode(Bytes::copy_from_slice(&proof.frame))?;
    let RemoteFrame::Request {
        request:
            RemoteRequest::StartManaged {
                key,
                command: signed_command,
                ..
            },
        ..
    } = &frame
    else {
        return Err(Error::UnsupportedTarget);
    };
    let key = *key;
    if input.call.name != SHELL_TOOL
        || target != proof.target
        || runner.remote_host != Some(target)
        || key.scope_id != runner.scope.id().0
        || key.idempotency_key != managed_idempotency_key(target, key.effect_id)
        || signed_command != &command
    {
        return Err(Error::UnsupportedTarget);
    }
    let workspace = runner.profile.workspace(project).await?;
    let remote = runner
        .profile
        .remote_workspace(runner.scope.id(), &workspace)
        .await?;
    remote.sync_scope(&runner.profile).await?;
    let executor = remote.connect().await?;
    let mut start_error = None;
    let status = match dispatch {
        ManagedDispatch::Start => match executor.run_managed(frame, key, wait).await {
            Ok(status) => Ok(status),
            Err(error) => {
                start_error = Some(error.to_string());
                match remote.connect().await {
                    Ok(executor) => executor.recover_managed(key, wait).await,
                    Err(error) => Err(error.into()),
                }
            }
        },
        ManagedDispatch::Reconcile => executor.recover_managed(key, wait).await,
    };
    let error = match (start_error, status.as_ref().err()) {
        (Some(start), Some(recovery)) => Some(format!("{start}; reconciliation: {recovery}")),
        (_, recovery) => recovery.map(ToString::to_string),
    };
    let (status, exit_code, signal) = match status {
        Ok(ManagedStatus::Exited { exit, .. }) => ("exited", exit.code, exit.signal),
        Ok(ManagedStatus::Reaped(_)) => ("cancelled", None, None),
        Ok(ManagedStatus::Running(_)) => ("running", None, None),
        Ok(ManagedStatus::Abandoned) => ("abandoned", None, None),
        Ok(ManagedStatus::Interrupted | ManagedStatus::Orphaned(_)) | Err(_) => {
            ("unknown", None, None)
        }
    };
    Ok(ToolEffectOutput {
        result: json!({
            "status": status,
            "exit_code": exit_code,
            "signal": signal,
            "managed_effect": hex::encode(key.effect_id),
            "error": error,
        }),
        is_error: status != "exited" || exit_code != Some(0),
        ..ToolEffectOutput::default()
    })
}
