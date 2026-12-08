//! Authorize native display operations against the current Session and Proc generation.

use crate::error::DaemonError;
use std::{fs::File, io::Read, os::unix::fs::MetadataExt, path::Component};

use nix::{
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};
use octoii_core::{
    BlockKind,
    browser::{BrowserError, BrowserLocation, BrowserOwner, BrowserReply, BrowserRequest},
};
use {
    octoii_protocol::browser::{BrowserPane, BrowserUpload, MAX_BROWSER_UPLOAD_BYTES},
    octoii_protocol::window::MountedBlock,
};

use super::*;

pub(super) fn browser_unavailable() -> DaemonError {
    GateError::Browser(BrowserError::ClientUnavailable).into()
}

impl ProcManager {
    pub(crate) async fn browser_request(
        &self,
        principal: &CallerPrincipal,
        request: BrowserRequest,
    ) -> Result<BrowserReply> {
        request.validate().map_err(GateError::Browser)?;
        let handle = match &request {
            BrowserRequest::Open {
                location: BrowserLocation::Host(_),
                ..
            } => {
                return self.host_browser(principal, request).await;
            }
            BrowserRequest::Observe { handle, .. }
            | BrowserRequest::Act { handle, .. }
            | BrowserRequest::Close { handle }
            | BrowserRequest::TakeControl { handle }
            | BrowserRequest::Release { handle }
            | BrowserRequest::SetProfile { handle, .. }
            | BrowserRequest::ApproveEval { handle, .. } => Some(*handle),
            _ => None,
        };
        if handle.is_some_and(|handle| self.host_browsers.contains(handle)) {
            return self.host_browser(principal, request).await;
        }
        let window = self.state.lock().await.window.upgrade();
        if let BrowserRequest::List { session } = request {
            let BrowserReply::Listed(mut rows) = self
                .host_browser(principal, BrowserRequest::List { session })
                .await?
            else {
                return Err(browser_unavailable());
            };
            if let Some(window) = window {
                let BrowserReply::Listed(mut client) = window
                    .browser(principal, BrowserRequest::List { session })
                    .await?
                else {
                    return Err(browser_unavailable());
                };
                rows.append(&mut client);
            }
            rows.sort_unstable_by_key(|row| row.handle);
            return Ok(BrowserReply::Listed(rows));
        }
        let window = window.ok_or_else(|| {
            if handle.is_some() {
                GateError::Browser(BrowserError::UnknownHandle).into()
            } else {
                browser_unavailable()
            }
        })?;
        window.browser(principal, request).await
    }

    pub(crate) async fn browser_authorize(
        &self,
        principal: &CallerPrincipal,
        operation: Operation,
    ) -> Result<()> {
        self.state
            .lock()
            .await
            .kernel
            .authorize(principal, operation, self.now())?;
        Ok(())
    }

    pub(crate) async fn browser_default_session(&self) -> Option<SessionId> {
        let state = self.state.lock().await;
        match state.kernel.sessions().collect::<Vec<_>>().as_slice() {
            [session] => Some(session.id),
            _ => None,
        }
    }

    pub(crate) async fn browser_block(&self, browser: BrowserPane) -> Result<MountedBlock> {
        let state = self.state.lock().await;
        let session = browser.handle.session;
        state
            .kernel
            .session(session)
            .ok_or(GateError::UnknownSession)?;
        let owner = match browser.created_by {
            BrowserOwner::Proc(owner) => {
                if state.kernel.proc(owner)?.session_id != session {
                    return Err(GateError::Unauthorized.into());
                }
                owner
            }
            // Generation zero identifies a pane with no attached Proc. Browser
            // operations always authorize the typed handle and its own lease.
            BrowserOwner::Human => ProcInstance {
                proc_id: ProcId(browser.handle.id),
                instance_gen: 0,
            },
        };
        let kind = BlockKind::Browser(browser.handle);
        state
            .store
            .browser_block(session, kind, owner, browser)
            .await
    }

    pub(crate) async fn record_browser_citation(
        &self,
        session: SessionId,
        target: ProcInstance,
        text: String,
    ) -> Result<octoii_protocol::window::AnchoredDraft> {
        let state = self.state.lock().await;
        let proc = state.kernel.proc(target)?;
        if proc.session_id != session || !proc.driver.has_entries() || !proc.state.accepts_input() {
            return Err(WindowError::DraftTargetUnavailable.into());
        }
        state.kernel.authorize(
            &CallerPrincipal::human_root(),
            Operation::SendProc(target),
            self.now(),
        )?;
        state.ensure_session_writer(session)?;
        state.store.record_browser_citation(proc, text).await
    }

    pub(crate) async fn browser_upload(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        paths: &[String],
    ) -> Result<Vec<BrowserUpload>> {
        let workspace = {
            let state = self.state.lock().await;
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
                .cloned()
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
    let root = pty::open_workspace(&workspace.root).map_err(host_error)?;
    if pty::identity(&root).map_err(host_error)? != workspace.identity {
        return Err(GateError::StaleWorkspace.into());
    }
    let mut remaining = MAX_BROWSER_UPLOAD_BYTES;
    paths
        .iter()
        .map(|path| {
            let mut directory = root.try_clone().map_err(host_error)?;
            let mut components = Path::new(path).components().peekable();
            while let Some(Component::Normal(name)) = components.next() {
                let Some(label) = name.to_str().filter(|name| upload_component(name)) else {
                    return Err(GateError::Unauthorized.into());
                };
                let flags =
                    OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
                if components.peek().is_some() {
                    directory = File::from(
                        openat(&directory, name, flags | OFlag::O_DIRECTORY, Mode::empty())
                            .map_err(|_| GateError::Unauthorized)?,
                    );
                    continue;
                }
                let file = File::from(
                    openat(&directory, name, flags, Mode::empty())
                        .map_err(|_| GateError::Unauthorized)?,
                );
                let metadata = file.metadata().map_err(host_error)?;
                if !metadata.is_file() || metadata.nlink() != 1 {
                    return Err(GateError::Unauthorized.into());
                }
                let mut bytes = Vec::new();
                file.take((remaining + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(host_error)?;
                if bytes.len() > remaining {
                    return Err(GateError::Browser(BrowserError::InvalidRequest(
                        "browser upload exceeds 128 KiB".into(),
                    ))
                    .into());
                }
                if bytes
                    .windows(b" PRIVATE KEY-----".len())
                    .any(|bytes| bytes == b" PRIVATE KEY-----")
                {
                    return Err(GateError::Unauthorized.into());
                }
                remaining -= bytes.len();
                return Ok(BrowserUpload {
                    name: label.into(),
                    bytes,
                });
            }
            Err(GateError::Unauthorized.into())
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
            identity: pty::workspace_identity(&root).unwrap(),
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
            let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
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
                let mut state = runtime.state.lock().await;
                let now = runtime.now();
                let previous = state.kernel.snapshot();
                let mut next = state.kernel.clone();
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
                state.publish(&previous, next).await.unwrap();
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
            let state = runtime.state.lock().await;
            let block = state
                .store
                .controlled_artifact(session.id, id)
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
