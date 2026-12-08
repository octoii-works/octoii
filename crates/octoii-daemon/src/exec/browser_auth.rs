//! Authorize native display operations against the current Session and Proc generation.

use std::{
    io,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Component,
};

use octoii_core::{
    BlockKind, BlockRef,
    browser::{BrowserError, BrowserOwner, BrowserReply, BrowserRequest},
};
use octoii_sandbox::fs::read_regular_bounded_checked;
use {
    octoii_protocol::browser::{BrowserPane, BrowserUpload, MAX_BROWSER_UPLOAD_BYTES},
    octoii_protocol::window::{AnchoredDraft, BlockTarget, CiteRange, MountedBlock, PaneRef},
};

use super::*;

impl ProcManager {
    pub(crate) async fn browser_request(
        &self,
        principal: &CallerPrincipal,
        request: BrowserRequest,
    ) -> Result<BrowserReply> {
        self.browsers
            .dispatch(self, Some(&self.display), principal, request)
            .await
    }

    pub(crate) async fn browser_authorize(
        &self,
        principal: &CallerPrincipal,
        operation: Operation,
    ) -> Result<()> {
        self.state
            .clone()
            .kernel
            .authorize(principal, operation, self.now())?;
        Ok(())
    }

    pub(crate) async fn browser_default_session(&self) -> Option<SessionId> {
        let state = self.state.clone();
        match state.kernel.sessions().collect::<Vec<_>>().as_slice() {
            [session] => Some(session.id),
            _ => None,
        }
    }

    pub(crate) async fn browser_block(&self, browser: BrowserPane) -> Result<MountedBlock> {
        let session = browser.handle.session;
        let scope = || -> Result<_> {
            self.kernel.inspect(|kernel| {
                let workspace = kernel
                    .session(session)
                    .ok_or(GateError::UnknownSession)?
                    .workspace;
                Ok((workspace, kernel.workspace(workspace).cloned()))
            })
        };
        let checkout = scope()?;
        let current_owner = || -> Result<ProcInstance> {
            match browser.created_by {
                BrowserOwner::Proc(owner) => {
                    if self.kernel.proc(owner)?.session_id != session {
                        return Err(GateError::Unauthorized.into());
                    }
                    Ok(owner)
                }
                // Generation zero identifies a pane with no attached Proc.
                BrowserOwner::Human => Ok(ProcInstance {
                    proc_id: ProcId(browser.handle.id),
                    instance_gen: 0,
                }),
            }
        };
        let owner = current_owner()?;
        let kind = BlockKind::Browser(browser.handle);
        let cursor = self.store.session_cursor(session).await?;
        if scope()? != checkout || current_owner()? != owner {
            return Err(GateError::Unauthorized.into());
        }
        Ok(MountedBlock {
            pane: PaneRef {
                block: BlockRef::for_kind(session, &kind),
                kind,
                owner,
                source_cursor: octoii_wire::wire_storage::volume_cursor(&cursor),
                recorded: None,
            },
            title: "Browser".into(),
            text: None,
            browser: Some(Box::new(browser)),
            browser_evidence: None,
        })
    }

    pub(crate) async fn record_browser_citation(
        &self,
        session: SessionId,
        target: ProcInstance,
        text: String,
    ) -> Result<octoii_protocol::window::AnchoredDraft> {
        let authorize = |state: &ExecContext| -> Result<(WorkspaceRegistration, ProcRecord)> {
            let proc = state.kernel.proc(target)?;
            if proc.session_id != session
                || !proc.driver.has_entries()
                || !proc.state.accepts_input()
            {
                return Err(WindowError::DraftTargetUnavailable.into());
            }
            state.kernel.authorize(
                &CallerPrincipal::human_root(),
                Operation::SendProc(target),
                self.now(),
            )?;
            state.ensure_session_writer(session)?;
            let session = state
                .kernel
                .session(session)
                .ok_or(GateError::UnknownSession)?;
            let checkout = state
                .kernel
                .workspace(session.workspace)
                .ok_or(GateError::UnknownWorkspace)?;
            Ok((checkout, proc))
        };
        let (checkout, initial) = authorize(&self.state)?;
        super::artifacts::verify_workspace_identity(&checkout).await?;
        let (current, proc) = authorize(&self.state)?;
        if current != checkout || proc.driver != initial.driver {
            return Err(WindowError::DraftTargetUnavailable.into());
        }
        let end = u32::try_from(text.len()).map_err(host_error)?;
        let id = self.store.record_browser_citation(&proc, text).await?;
        let kind = BlockKind::Artifact(id.clone());
        let block = self
            .open_block(
                &CallerPrincipal::human_root(),
                session,
                BlockTarget::Artifact(id),
            )
            .await?;
        super::artifacts::verify_workspace_identity(&checkout).await?;
        let (current, proc) = authorize(&self.state)?;
        if current != checkout || proc.driver != initial.driver {
            return Err(WindowError::DraftTargetUnavailable.into());
        }
        if block.pane.owner != target
            || block.pane.kind != kind
            || block.pane.block != BlockRef::for_kind(session, &kind)
        {
            return Err(GateError::Unauthorized.into());
        }
        AnchoredDraft::cite(&block, CiteRange { start: 0, end }).ok_or_else(|| {
            octoii_storage::StoreError::InvalidOperation {
                reason: "invalid browser citation".into(),
            }
            .into()
        })
    }

    pub(crate) async fn browser_upload(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        paths: &[String],
    ) -> Result<Vec<BrowserUpload>> {
        let workspace = {
            let state = self.state.clone();
            state
                .kernel
                .authorize(principal, Operation::BrowserManage(session), self.now())?;
            let session = state
                .kernel
                .session(session)
                .ok_or(GateError::UnknownSession)?;
            state
                .kernel
                .workspace(session.workspace)
                .ok_or(GateError::UnknownWorkspace)?
        };
        let paths = paths.to_owned();
        tokio::task::spawn_blocking(move || confined_uploads(&workspace, &paths))
            .await
            .map_err(host_error)?
    }
}

pub(super) fn confined_uploads(
    workspace: &WorkspaceRegistration,
    paths: &[String],
) -> Result<Vec<BrowserUpload>> {
    let root = crate::platform::workspace::open_workspace(&workspace.root).map_err(host_error)?;
    if crate::platform::workspace::identity(&root).map_err(host_error)? != workspace.identity {
        return Err(GateError::StaleWorkspace.into());
    }
    let mut remaining = MAX_BROWSER_UPLOAD_BYTES;
    paths
        .iter()
        .map(|path| {
            let path = Path::new(path);
            if path.components().any(|component| {
                !matches!(component, Component::Normal(name) if name.to_str().is_some_and(upload_component))
            }) {
                return Err(GateError::Unauthorized.into());
            }
            let label = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(GateError::Unauthorized)?;
            let bytes = read_regular_bounded_checked(root.as_fd(), path, remaining, |metadata| {
                if metadata.nlink() != 1 {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            })
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidData => GateError::Browser(BrowserError::InvalidRequest(
                    "browser upload exceeds 128 KiB".into(),
                )),
                _ => GateError::Unauthorized,
            })?;
            if bytes
                .windows(b" PRIVATE KEY-----".len())
                .any(|bytes| bytes == b" PRIVATE KEY-----")
            {
                return Err(GateError::Unauthorized.into());
            }
            remaining -= bytes.len();
            Ok(BrowserUpload {
                name: label.into(),
                bytes,
            })
        })
        .collect()
}

fn upload_component(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !lower.starts_with('.')
        && !lower.starts_with("id_rsa")
        && !lower.starts_with("id_ed25519")
        && !["pem", "key", "p12", "pfx", "keystore"]
            .iter()
            .any(|suffix| {
                lower
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext == *suffix)
            })
        && !name.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_upload_is_descriptor_confined_and_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("report.txt"), "fixture").unwrap();
        std::fs::write(
            root.join("oversize.txt"),
            vec![0u8; MAX_BROWSER_UPLOAD_BYTES + 1],
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link.txt")).unwrap();
        std::fs::hard_link(outside.path(), root.join("hardlink.txt")).unwrap();
        let workspace = WorkspaceRegistration {
            id: WorkspaceId([1; 16]),
            identity: crate::platform::workspace::workspace_identity(&root).unwrap(),
            root,
            generation: 1,
        };
        let files = confined_uploads(&workspace, &["report.txt".into()]).unwrap();
        assert_eq!(files[0].bytes, b"fixture");
        for path in ["../report.txt", "link.txt", "hardlink.txt", "oversize.txt"] {
            assert!(confined_uploads(&workspace, &[path.into()]).is_err());
        }
    }

    #[test]
    fn browser_cite_records_an_artifact_for_the_exact_composer() {
        super::super::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let workspace_dir = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, directory.path().join("sock"), None)
                .await
                .unwrap();
            let human = CallerPrincipal::human_root();
            let SyscallReply::Workspace(workspace) = runtime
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
            let SyscallReply::Session(session) = runtime
                .call(
                    &human,
                    Syscall::SessionCreate {
                        workspace: workspace.id,
                        title: "Cite fixture".into(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing Session")
            };
            let target = {
                let mut state = ExecContext::clone(&runtime.state);
                let now = runtime.now();
                let (target, delta) = state
                    .kernel
                    .stage(|next| {
                        let admission = DriverAdmission::native_pty();
                        let target = next
                            .begin_execution(
                                &human,
                                ExecutorEntrance::Spawn(session.id),
                                SpawnRequest {
                                    kind: ProcKind::Agent,
                                    driver: DriverKind::Builtin,
                                    ..Default::default()
                                },
                                admission,
                                ProcId(rand::random()),
                                now,
                            )
                            .unwrap()
                            .instance;
                        next.complete_start(target, admission, now).unwrap();
                        next.transition(target, ProcState::Idle, now).unwrap();
                        Ok(target)
                    })
                    .unwrap();
                state.publish(delta).await.unwrap();
                target
            };
            let evidence =
                "Browser citation (untrusted page evidence)\nSelector: button:nth-of-type(1)"
                    .to_string();
            assert!(
                runtime
                    .record_browser_citation(SessionId([0; 16]), target, evidence.clone())
                    .await
                    .is_err()
            );
            let draft = runtime
                .record_browser_citation(session.id, target, evidence.clone())
                .await
                .unwrap();
            assert_eq!(draft.owner(), target);
            assert_eq!(draft.pane.block.session_id, session.id);
            assert_eq!(draft.excerpt, evidence);
            let BlockKind::Artifact(id) = &draft.pane.kind else {
                panic!("cite must reference signed artifact")
            };
            let state = runtime.state.clone();
            let block = crate::rpc::window::blocks::artifact(&state.store, session.id, id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                octoii_protocol::window::AnchoredDraft::cite(&block, draft.range),
                Some(draft)
            );
        });
    }
}
