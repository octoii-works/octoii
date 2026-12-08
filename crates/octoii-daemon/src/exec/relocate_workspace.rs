use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use {
    octoii_core::{CallerPrincipal, GateError, Operation, WorkspaceId, WorkspaceRegistration},
    octoii_protocol::syscall::SyscallReply,
};

use crate::store::files;

use super::{ExecContext, Result, host_error};

const JOURNAL: &str = "proc.v1/workspace-relocation.json";
const MAX_JOURNAL: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
enum Phase {
    Prepare,
    Fence,
    Commit,
    Recover,
}

#[derive(Deserialize, Serialize)]
struct Relocation {
    phase: Phase,
    source: WorkspaceRegistration,
    destination: WorkspaceRegistration,
}

impl ExecContext {
    pub(crate) async fn relocate_workspace(
        &mut self,
        principal: &CallerPrincipal,
        workspace: WorkspaceId,
        destination: PathBuf,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        self.kernel
            .authorize(principal, Operation::RegisterWorkspace, now_ms)?;
        let journal = self.profile_root.join(JOURNAL);
        if files::read(&journal, MAX_JOURNAL)
            .map_err(host_error)?
            .is_some()
        {
            self.recover_workspace_relocation(now_ms).await?;
        }
        let source = self
            .kernel
            .workspace(workspace)
            .ok_or(GateError::UnknownWorkspace)?;
        let root = destination.canonicalize().map_err(host_error)?;
        if root.starts_with(&self.profile_root) {
            return Err(
                GateError::InvalidRequest("workspace is inside the daemon profile".into()).into(),
            );
        }
        let identity = crate::platform::workspace::workspace_identity(&root).map_err(host_error)?;
        if root == source.root && identity == source.identity {
            return Ok(SyscallReply::Workspace(source));
        }
        let destination = WorkspaceRegistration {
            id: workspace,
            root,
            identity,
            generation: source
                .generation
                .checked_add(1)
                .ok_or(GateError::StaleWorkspace)?,
        };
        let _edit = self.workspace_pending.reserve(workspace)?;
        self.kernel
            .fence_workspace_relocation(&source, &destination)?;
        self.require_relocation_quiescence(workspace)?;
        let mut relocation = Relocation {
            phase: Phase::Prepare,
            source,
            destination,
        };
        save(&journal, &relocation)?;
        self.finish_relocation(principal, &journal, &mut relocation, now_ms)
            .await?;
        Ok(SyscallReply::Workspace(relocation.destination))
    }

    pub(crate) async fn recover_workspace_relocation(&mut self, now_ms: u64) -> Result<()> {
        let journal = self.profile_root.join(JOURNAL);
        let Some(bytes) = files::read(&journal, MAX_JOURNAL).map_err(host_error)? else {
            return Ok(());
        };
        let mut relocation: Relocation = serde_json::from_slice(&bytes).map_err(host_error)?;
        let _edit = self.workspace_pending.reserve(relocation.source.id)?;
        let registered = self
            .kernel
            .workspace(relocation.source.id)
            .ok_or(GateError::UnknownWorkspace)?;
        if (registered == relocation.source && relocation.phase == Phase::Recover)
            || (registered == relocation.destination
                && matches!(relocation.phase, Phase::Prepare | Phase::Fence))
        {
            return Err(GateError::StaleWorkspace.into());
        }
        if registered == relocation.source
            && (self
                .kernel
                .fence_workspace_relocation(&relocation.source, &relocation.destination)
                .is_err()
                || self
                    .require_relocation_quiescence(relocation.source.id)
                    .is_err()
                || crate::platform::workspace::workspace_identity(&relocation.destination.root)
                    .ok()
                    != Some(relocation.destination.identity))
        {
            tracing::warn!(workspace = %registered.id, "discarding a Workspace relocation that cannot be safely resumed");
            return remove(&journal);
        }
        self.finish_relocation(
            &CallerPrincipal::human_root(),
            &journal,
            &mut relocation,
            now_ms,
        )
        .await
    }

    async fn finish_relocation(
        &mut self,
        principal: &CallerPrincipal,
        journal: &Path,
        relocation: &mut Relocation,
        now_ms: u64,
    ) -> Result<()> {
        if self.kernel.workspace(relocation.source.id).as_ref() != Some(&relocation.destination) {
            self.kernel
                .fence_workspace_relocation(&relocation.source, &relocation.destination)?;
            self.require_relocation_quiescence(relocation.source.id)?;
            relocation.phase = Phase::Fence;
            save(journal, relocation)?;
            if crate::platform::workspace::workspace_identity(&relocation.destination.root)
                .map_err(host_error)?
                != relocation.destination.identity
            {
                return Err(GateError::StaleWorkspace.into());
            }
            let (workspaces, delta) = self.kernel.stage(|tx| {
                tx.relocate_workspace(
                    principal,
                    &relocation.source,
                    relocation.destination.clone(),
                    now_ms,
                )?;
                let workspaces = tx.workspaces().cloned().collect::<Vec<_>>();
                Ok(workspaces)
            })?;
            relocation.phase = Phase::Commit;
            save(journal, relocation)?;
            if let Err(error) = self.store.write_workspaces(&workspaces).await {
                self.workspace_pending.set(Some(relocation.source.id));
                return Err(error);
            }
            self.kernel.apply_delta(delta)?;
        }
        relocation.phase = Phase::Recover;
        save(journal, relocation)?;
        remove(journal)
    }

    fn require_relocation_quiescence(&self, workspace: WorkspaceId) -> Result<()> {
        if self.receiver_workspaces.is_active(workspace)
            || self
                .exec_exits
                .try_lock()
                .map_err(|_| GateError::Stopping)?
                .workspace_has_unresolved(workspace)
                .map_err(host_error)?
        {
            return Err(GateError::InvalidRequest(
                "settle receiver-side dispatches before relocating their Workspace".into(),
            )
            .into());
        }
        Ok(())
    }
}

fn save(path: &Path, relocation: &Relocation) -> Result<()> {
    let bytes = serde_json::to_vec(relocation).map_err(host_error)?;
    if bytes.len() > MAX_JOURNAL {
        return Err(GateError::InvalidRequest(
            "workspace relocation exceeds its record bound".into(),
        )
        .into());
    }
    files::publish(path, &bytes).map_err(host_error)
}

fn remove(path: &Path) -> Result<()> {
    std::fs::remove_file(path).map_err(host_error)?;
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("missing relocation directory"))
        .map_err(host_error)?;
    std::fs::File::open(directory)
        .and_then(|dir| dir.sync_all())
        .map_err(host_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::ProcManager;
    use octoii_protocol::syscall::Syscall;

    #[tokio::test]
    async fn workspace_recovery_finishes_the_record_without_reusing_its_generation() {
        let home = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(home.path()).await.unwrap();
        let socket = home.path().join(octoii_protocol::rpc::SOCKET_NAME);
        let runtime = ProcManager::open(&profile, socket.clone(), None)
            .await
            .unwrap();
        let human = CallerPrincipal::human_root();
        let SyscallReply::Workspace(source) = runtime
            .call(
                &human,
                Syscall::WorkspaceRegister {
                    path: source_dir.path().to_owned(),
                    id: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected workspace registration")
        };
        let path = target_dir.path().canonicalize().unwrap();
        let destination = WorkspaceRegistration {
            id: source.id,
            generation: source.generation + 1,
            identity: crate::platform::workspace::workspace_identity(&path).unwrap(),
            root: path,
        };
        let journal = home.path().join(JOURNAL);
        save(
            &journal,
            &Relocation {
                phase: Phase::Commit,
                source: source.clone(),
                destination: destination.clone(),
            },
        )
        .unwrap();
        drop(runtime);

        let runtime = ProcManager::open(&profile, socket, None).await.unwrap();
        let reply = runtime
            .call(
                &human,
                Syscall::WorkspaceRegister {
                    path: destination.root.clone(),
                    id: Some(source.id),
                },
            )
            .await
            .unwrap();
        assert_eq!(reply, SyscallReply::Workspace(destination.clone()));
        assert!(!journal.exists());
        let reply = runtime
            .call(
                &human,
                Syscall::WorkspaceRelocate {
                    workspace: source.id,
                    destination: destination.root.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(reply, SyscallReply::Workspace(destination));
    }
}
