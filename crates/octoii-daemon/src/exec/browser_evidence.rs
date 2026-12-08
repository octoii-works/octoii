//! Store screenshot bytes on the capturing Host and sign their address at the Session writer.

use octoii_core::{
    ArtifactPointer, BlockRef, HostId,
    browser::{BrowserHandle, BrowserOwner, BrowserScreenshot, BrowserTarget},
};

use crate::{
    browser::projection as browser_projection, peer_mesh::transport::ExecConnection,
    store::CaptureProvenance,
};

use super::{artifacts::verify_workspace_identity, host_chrome::CapturedPng, *};

impl ProcManager {
    pub(crate) async fn cache_local_host_browser_capture(
        &self,
        png: &CapturedPng,
    ) -> Result<ArtifactPointer> {
        let pointer = capture_pointer(self.kernel.host(), png)?;
        self.store.cache_artifact(pointer, &png.png).await?;
        Ok(pointer)
    }

    pub(crate) async fn cache_host_browser_capture(
        &self,
        session: SessionId,
        workspace: WorkspaceId,
        generation: u64,
        peer: HostId,
        png: &CapturedPng,
    ) -> Result<ArtifactPointer> {
        let checkout = self
            .kernel
            .workspace(workspace)
            .ok_or(GateError::UnknownWorkspace)?;
        if checkout.generation != generation {
            return Err(GateError::StaleWorkspace.into());
        }
        verify_workspace_identity(&checkout).await?;
        let pointer = capture_pointer(self.kernel.host(), png)?;
        self.store.cache_artifact(pointer, &png.png).await?;
        self.recheck_capture_checkout(&checkout).await?;
        self.store
            .record_capture_provenance(CaptureProvenance {
                session,
                workspace,
                generation,
                peer,
                pointer,
            })
            .await?;
        self.recheck_capture_checkout(&checkout).await?;
        Ok(pointer)
    }

    pub(crate) async fn record_host_browser_capture(
        &self,
        principal: &CallerPrincipal,
        handle: BrowserHandle,
        owner: BrowserOwner,
        target: &BrowserTarget,
        dimensions: (u32, u32),
        pointer: ArtifactPointer,
    ) -> Result<BrowserScreenshot> {
        let authorize =
            |state: &ExecContext| -> Result<(WorkspaceRegistration, Option<ProcRecord>)> {
                state.kernel.authorize(
                    principal,
                    Operation::BrowserCapture(handle.session, owner),
                    self.now(),
                )?;
                let session = state
                    .kernel
                    .session(handle.session)
                    .ok_or(GateError::UnknownSession)?;
                let checkout = state
                    .kernel
                    .workspace(session.workspace)
                    .ok_or(GateError::UnknownWorkspace)?;
                state.ensure_session_writer(handle.session)?;
                let proc = match owner {
                    BrowserOwner::Proc(instance) => {
                        let proc = state.kernel.proc(instance)?;
                        if proc.session_id != handle.session
                            || !proc.state.accepts_input()
                            || state.kernel.is_stopping(instance)
                        {
                            return Err(GateError::Unauthorized.into());
                        }
                        Some(proc)
                    }
                    BrowserOwner::Human => None,
                };
                Ok((checkout, proc))
            };
        let (checkout, _) = authorize(&self.state)?;
        let target = browser_projection::safe_target(target);
        target.validate().map_err(GateError::Browser)?;
        let origin = match &target {
            BrowserTarget::HostPort { host, .. } => *host,
            BrowserTarget::Url(_) => self.kernel.host(),
        };
        let (width, height) = dimensions;
        if pointer.origin != origin || !valid_dimensions(width, height) {
            return Err(GateError::Unauthorized.into());
        }
        verify_workspace_identity(&checkout).await?;
        let (current_checkout, proc) = authorize(&self.state)?;
        if current_checkout != checkout {
            return Err(GateError::StaleWorkspace.into());
        }
        let evidence = self
            .store
            .write_browser_evidence(handle.session, proc.as_ref(), target, pointer)
            .await?;
        if let Some(proc) = &proc {
            self.state
                .clone()
                .entry_sources
                .publish_checkpoint(proc.instance());
        }
        verify_workspace_identity(&checkout).await?;
        if authorize(&self.state)?.0 != checkout {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(BrowserScreenshot {
            width,
            height,
            evidence,
        })
    }

    pub(crate) async fn browser_handoff(
        &self,
        principal: &CallerPrincipal,
        block: BlockRef,
    ) -> Result<BrowserTarget> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let authorize = || -> Result<()> {
            self.kernel.authorize(
                principal,
                Operation::ReadArtifact(block.session_id),
                self.now(),
            )?;
            self.kernel.authorize(
                principal,
                Operation::BrowserOpen(block.session_id),
                self.now(),
            )?;
            Ok(())
        };
        authorize()?;
        let scope = self
            .kernel
            .session(block.session_id)
            .map(|row| row.workspace);
        let evidence = self
            .store
            .browser_evidence(block)
            .await?
            .ok_or(GateError::UnknownSession)?;
        authorize()?;
        if self
            .kernel
            .session(block.session_id)
            .map(|row| row.workspace)
            != scope
        {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(evidence.target)
    }

    pub(super) async fn browser_capture_for_peer(
        &self,
        connection: &ExecConnection,
        session: SessionId,
        digest: [u8; 32],
    ) -> Result<Option<Vec<u8>>> {
        let peer = connection.peer();
        let Some(record) = self.store.capture_provenance(session, peer, digest).await? else {
            return Ok(None);
        };
        let checkout = self
            .kernel
            .workspace(record.workspace)
            .ok_or(GateError::Unauthorized)?;
        if checkout.generation != record.generation || record.pointer.origin != self.kernel.host() {
            return Err(GateError::StaleWorkspace.into());
        }
        let authorize_peer = || {
            connection
                .authorize(
                    record.workspace,
                    record.generation,
                    octoii_core::AccessMode::ReadOnly,
                )
                .map_err(host_error)
        };
        authorize_peer()?;
        self.recheck_capture_checkout(&checkout).await?;
        let bytes = self
            .store
            .artifact_bytes(record.pointer)
            .await?
            .ok_or(GateError::Unauthorized)?;
        let current = self.store.capture_provenance(session, peer, digest).await?;
        self.recheck_capture_checkout(&checkout).await?;
        authorize_peer()?;
        if current.is_none_or(|row| {
            row.session != record.session
                || row.workspace != record.workspace
                || row.generation != record.generation
                || row.peer != record.peer
                || row.pointer != record.pointer
        }) {
            return Err(GateError::Unauthorized.into());
        }
        Ok(Some(bytes))
    }

    async fn recheck_capture_checkout(&self, checkout: &WorkspaceRegistration) -> Result<()> {
        verify_workspace_identity(checkout).await?;
        if self.kernel.workspace(checkout.id).as_ref() != Some(checkout) {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
    }
}

fn valid_dimensions(width: u32, height: u32) -> bool {
    (1..=4096).contains(&width) && (1..=4096).contains(&height)
}

fn capture_pointer(origin: HostId, png: &CapturedPng) -> Result<ArtifactPointer> {
    let expected = [png.width.to_be_bytes(), png.height.to_be_bytes()].concat();
    if png.png.len() < 33
        || png.png.len() > ArtifactPointer::MAX_BYTES
        || !valid_dimensions(png.width, png.height)
        || !png.png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        || png.png[16..24] != expected
    {
        return Err(GateError::InvalidRequest("invalid browser PNG".into()).into());
    }
    Ok(ArtifactPointer {
        origin,
        digest: *blake3::hash(&png.png).as_bytes(),
        size: u32::try_from(png.png.len()).map_err(host_error)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> CapturedPng {
        CapturedPng {
            width: 1,
            height: 1,
            png: hex::decode(concat!(
                "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489",
                "0000000a49444154789c636000000002000148afa4710000000049454e44ae426082"
            ))
            .unwrap(),
        }
    }

    #[test]
    fn browser_artifact_binds_dimensions_and_digest_to_the_png() {
        let mut img = png();
        let pointer = capture_pointer(HostId([1; 32]), &img).unwrap();
        assert_eq!(pointer.digest, *blake3::hash(&img.png).as_bytes());
        img.height = 2;
        assert!(capture_pointer(HostId([1; 32]), &img).is_err());
    }

    #[test]
    fn browser_artifact_is_canonical_and_handoff_uses_the_signed_target() {
        super::super::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, directory.path().join("sock"), None)
                .await
                .unwrap();
            let human = CallerPrincipal::human_root();
            let SyscallReply::Workspace(workspace) = runtime
                .call(
                    &human,
                    Syscall::WorkspaceRegister {
                        path: workspace.path().into(),
                        id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing Workspace")
            };
            let SyscallReply::Session(session) = runtime
                .call(
                    &human,
                    Syscall::SessionCreate {
                        workspace: workspace.id,
                        title: "Browser fixture".into(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing Session")
            };
            let host = runtime.state.clone().kernel.host();
            let img = png();
            let pointer = runtime
                .cache_local_host_browser_capture(&img)
                .await
                .unwrap();
            let handle = BrowserHandle {
                session: session.id,
                id: [3; 16],
            };
            let screen = runtime
                .record_host_browser_capture(
                    &human,
                    handle,
                    BrowserOwner::Human,
                    &BrowserTarget::Url("https://example.test/page?fixture=hidden#private".into()),
                    (img.width, img.height),
                    pointer,
                )
                .await
                .unwrap();
            let block = screen.evidence.artifact.block;
            assert_eq!(
                runtime.browser_handoff(&human, block).await.unwrap(),
                BrowserTarget::Url("https://example.test/page".into())
            );
            assert!(
                runtime
                    .browser_handoff(&CallerPrincipal::host_schedule(), block)
                    .await
                    .is_err()
            );
            drop(runtime);
            let reopened = ProcManager::open(&profile, directory.path().join("sock"), None)
                .await
                .unwrap();
            let state = reopened.state.clone();
            let mounted = crate::rpc::window::blocks::artifact(
                &state.store,
                session.id,
                &hex::encode(pointer.digest),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(mounted.browser_evidence.as_deref(), Some(&screen.evidence));
            assert_eq!(
                state.store.artifact_bytes(pointer).await.unwrap(),
                Some(img.png.clone())
            );
            drop(state);

            let requester = HostId([7; 32]);
            reopened
                .cache_host_browser_capture(
                    session.id,
                    workspace.id,
                    workspace.generation,
                    requester,
                    &img,
                )
                .await
                .unwrap();
            let state = reopened.state.clone();
            let capture = state
                .store
                .capture_provenance(session.id, requester, pointer.digest)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(capture.workspace, workspace.id);
            assert_eq!(capture.pointer.origin, host);
            assert!(
                state
                    .store
                    .capture_provenance(session.id, HostId([8; 32]), pointer.digest)
                    .await
                    .unwrap()
                    .is_none()
            );
        });
    }
}
