//! A host-approved Browser preview imports a bounded, immutable snapshot from a local provider.

use std::{
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use octoii_client::ui_os::{ControlledBlock, PaneRef, UiError};
use octoii_core::proc_kernel::{
    BlockKind, BlockRef, CallerPrincipal, Operation, ProcInstance, SessionId,
};
use serde::Deserialize;
use tokio::{io::AsyncReadExt, net::UnixStream, time::timeout};

use super::{Runtime, State, ui_error};
use crate::proc_os::files;

const MAX_MANIFEST: usize = 4096;
const MAX_BODY: usize = 32 * 1024;
const FETCH_LIMIT: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    session: String,
    proc: String,
    instance_gen: u64,
    title: String,
    socket: String,
    content_blake3: String,
    #[serde(default)]
    allow_capture: bool,
}

impl Preview {
    fn read(root: &Path, id: &str) -> Result<Self, UiError> {
        if !lower_hex(id, 64) {
            return Err(UiError::UnknownBlock);
        }
        let directory = root.join("proc.v1/previews");
        let keys = directory.join(format!("{id}.json"));
        let metadata = std::fs::symlink_metadata(&directory).map_err(|_| UiError::UnknownBlock)?;
        if !metadata.is_dir()
            || metadata.uid() != nix::unistd::geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(UiError::UnknownBlock);
        }
        let bytes = files::read(&keys, MAX_MANIFEST)
            .map_err(|_| UiError::UnknownBlock)?
            .ok_or(UiError::UnknownBlock)?;
        if blake3::hash(&bytes).to_hex().as_str() != id {
            return Err(UiError::UnknownBlock);
        }
        let preview: Self = serde_json::from_slice(&bytes).map_err(|_| UiError::UnknownBlock)?;
        let socket = preview
            .socket
            .strip_suffix(".sock")
            .ok_or(UiError::UnknownBlock)?;
        if preview.title.trim().is_empty()
            || preview.title.len() > 256
            || preview.title.chars().any(char::is_control)
            || socket.is_empty()
            || socket.len() > 40
            || !socket
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            || !lower_hex(&preview.content_blake3, 64)
        {
            return Err(UiError::UnknownBlock);
        }
        Ok(preview)
    }

    fn owner(&self, session: SessionId) -> Result<ProcInstance, UiError> {
        if self.session.parse::<SessionId>().ok() != Some(session) {
            return Err(UiError::UnknownBlock);
        }
        Ok(ProcInstance {
            proc_id: self.proc.parse().map_err(|_| UiError::UnknownBlock)?,
            instance_gen: self.instance_gen,
        })
    }

    async fn load_document(&self, root: PathBuf) -> Result<String, UiError> {
        let path = root.join("proc.v1/previews").join(&self.socket);
        let metadata = std::fs::symlink_metadata(&path).map_err(|_| UiError::UnknownBlock)?;
        if !metadata.file_type().is_socket() || metadata.uid() != nix::unistd::geteuid().as_raw() {
            return Err(UiError::UnknownBlock);
        }
        let document = timeout(FETCH_LIMIT, async {
            let mut stream = UnixStream::connect(path).await?;
            let size = stream.read_u32().await? as usize;
            if !(1..=MAX_BODY).contains(&size) {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            let mut bytes = vec![0; size];
            stream.read_exact(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        })
        .await
        .map_err(|_| UiError::UnknownBlock)?
        .map_err(|_| UiError::UnknownBlock)?;
        if blake3::hash(&document).to_hex().as_str() != self.content_blake3 {
            return Err(UiError::UnknownBlock);
        }
        let document = String::from_utf8(document).map_err(|_| UiError::UnknownBlock)?;
        if document
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
        {
            return Err(UiError::UnknownBlock);
        }
        Ok(document)
    }
}

fn lower_hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl State {
    fn authorize_preview(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        id: &str,
        capture: bool,
        now: u64,
    ) -> Result<(Preview, ProcInstance), UiError> {
        self.kernel
            .authorize(principal, Operation::ReadSession(session), now)?;
        let grant = Preview::read(&self.profile_root, id)?;
        let owner = grant.owner(session)?;
        self.kernel
            .authorize(principal, Operation::ReadPreview(session, owner), now)?;
        if capture {
            if !grant.allow_capture {
                return Err(UiError::CaptureUnavailable);
            }
            self.kernel
                .authorize(principal, Operation::CapturePreview(session, owner), now)?;
        }
        let proc = self.kernel.proc(owner)?;
        if proc.session_id != session {
            return Err(UiError::UnknownBlock);
        }
        Ok((grant, owner))
    }

    pub(super) fn authorize_preview_pane(
        &self,
        principal: &CallerPrincipal,
        pane: &PaneRef,
        capture: bool,
        now: u64,
    ) -> Result<(), UiError> {
        let BlockKind::Browser(id) = &pane.kind else {
            return Err(UiError::PaneChanged);
        };
        let session = pane.block.session_id;
        let (_, owner) = self.authorize_preview(principal, session, id, capture, now)?;
        if pane.owner != owner || pane.block != BlockRef::for_kind(session, &pane.kind) {
            return Err(UiError::PaneChanged);
        }
        Ok(())
    }
}

impl Runtime {
    pub(super) async fn open_preview(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        id: &str,
    ) -> Result<ControlledBlock, UiError> {
        let (preview, owner, root) = {
            let state = self.state.lock().await;
            state
                .kernel
                .authorize(principal, Operation::UiOpen(session), self.now())?;
            let (preview, owner) =
                state.authorize_preview(principal, session, id, false, self.now())?;
            (preview, owner, state.profile_root.clone())
        };
        let text = preview.load_document(root).await?;
        let state = self.state.lock().await;
        state
            .kernel
            .authorize(principal, Operation::UiOpen(session), self.now())?;
        state.authorize_preview(principal, session, id, false, self.now())?;
        let proc = state.kernel.proc(owner)?;
        let mut block = state
            .store
            .controlled_proc_block(proc, BlockKind::Browser(id.into()))
            .await
            .map_err(ui_error)?;
        block.title = preview.title;
        block.text = Some(text);
        Ok(block)
    }

    pub(in crate::proc_os) async fn authorize_preview_metadata(
        &self,
        principal: &CallerPrincipal,
        pane: &PaneRef,
    ) -> Result<(), UiError> {
        self.state
            .lock()
            .await
            .authorize_preview_pane(principal, pane, false, self.now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_client::ui_os::BlockTarget;
    use octoii_core::proc_kernel::{
        AccessMode, Capability, DriverAdmission, GateError, ProcClaims, ProcId, ProcKind,
        SpawnRequest, Syscall, SyscallReply,
    };
    use serde_json::json;
    use tokio::{io::AsyncWriteExt, net::UnixListener};

    #[test]
    fn preview_grants_do_not_reassign_stored_proc_capabilities() {
        for (tag, capability) in [
            (6, Capability::Spawn),
            (7, Capability::SendInput),
            (13, Capability::ReadProfiles),
            (14, Capability::CaptureTerminal),
            (15, Capability::ReadPreview),
            (16, Capability::CapturePreview),
        ] {
            assert_eq!(
                postcard::from_bytes::<Capability>(&[tag]).unwrap(),
                capability
            );
        }
    }

    #[tokio::test]
    async fn browser_reads_and_captures_only_the_approved_document_for_its_proc() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(temp.path()).await.unwrap();
        let runtime = Runtime::open(&profile, temp.path().join("proc.sock"), None)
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
            panic!("missing workspace");
        };
        let mut sessions = Vec::new();
        for title in ["Preview Session", "Other Session"] {
            let SyscallReply::Session(session) = runtime
                .call(
                    &human,
                    Syscall::SessionCreate {
                        workspace: workspace.id,
                        title: title.into(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing Session");
            };
            sessions.push(session.id);
        }
        let [session, foreign] = sessions[..] else {
            unreachable!()
        };
        let owner = {
            let mut state = runtime.state.lock().await;
            let old = state.kernel.snapshot();
            let mut next = state.kernel.clone();
            let admission = DriverAdmission::native_pty();
            let staged = next
                .begin_spawn(
                    &human,
                    session,
                    SpawnRequest {
                        program: "/bin/sh".into(),
                        kind: ProcKind::Agent,
                        access_mode: AccessMode::Full,
                        ..SpawnRequest::default()
                    },
                    admission,
                    ProcId([23; 16]),
                    runtime.now(),
                )
                .unwrap();
            next.complete_start(staged.instance, admission, runtime.now())
                .unwrap();
            state.publish(&old, next).await.unwrap();
            staged.instance
        };
        let directory = temp.path().join("proc.v1/previews");
        files::private_directory(&directory).unwrap();
        let socket = UnixListener::bind(directory.join("report.sock")).unwrap();
        let good = "Approved local preview";
        let provider = tokio::spawn(async move {
            for text in [good, "Different content from the same socket"] {
                let (mut client, _) = socket.accept().await.unwrap();
                client.write_u32(text.len() as u32).await.unwrap();
                client.write_all(text.as_bytes()).await.unwrap();
            }
        });
        let manifest = json!({
            "session": session.to_string(),
            "proc": owner.proc_id.to_string(),
            "instance_gen": owner.instance_gen,
            "title": "Approved Browser",
            "socket": "report.sock",
            "content_blake3": blake3::hash(good.as_bytes()).to_hex().as_str(),
            "allow_capture": true
        })
        .to_string();
        let id = blake3::hash(manifest.as_bytes()).to_hex().to_string();
        let path = directory.join(format!("{id}.json"));
        files::publish(&path, manifest.as_bytes()).unwrap();
        let target = BlockTarget::Browser(id);
        let mut claims = ProcClaims::pty(owner, session, runtime.now() + 60_000);
        let baseline = CallerPrincipal::from_proc_claims(claims.clone());
        assert_eq!(
            runtime.open_block(&baseline, session, target.clone()).await,
            Err(UiError::Gate(GateError::Unauthorized))
        );
        assert_eq!(
            runtime.open_block(&human, foreign, target.clone()).await,
            Err(UiError::UnknownBlock)
        );

        claims.capabilities.insert(Capability::ReadPreview);
        claims.capabilities.insert(Capability::CaptureView);
        let reader = CallerPrincipal::from_proc_claims(claims.clone());
        let block = runtime
            .open_block(&reader, session, target.clone())
            .await
            .unwrap();
        assert_eq!(block.pane.owner, owner);
        assert_eq!(block.text.as_deref(), Some(good));
        assert!(
            runtime
                .authorize_preview_metadata(&reader, &block.pane)
                .await
                .is_ok()
        );
        assert_eq!(
            runtime.capture_workspace(&reader, &block.pane, false).await,
            Err(UiError::Gate(GateError::Unauthorized))
        );

        claims.capabilities.insert(Capability::CapturePreview);
        let capturer = CallerPrincipal::from_proc_claims(claims);
        assert!(
            runtime
                .capture_workspace(&capturer, &block.pane, false)
                .await
                .is_ok()
        );
        assert_eq!(
            runtime.open_block(&reader, session, target.clone()).await,
            Err(UiError::UnknownBlock)
        );
        provider.await.unwrap();
        let mut wrong_pane = block.pane.clone();
        wrong_pane.owner.instance_gen += 1;
        assert_eq!(
            runtime
                .authorize_preview_metadata(&human, &wrong_pane)
                .await,
            Err(UiError::PaneChanged)
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            runtime
                .capture_workspace(&capturer, &block.pane, false)
                .await,
            Err(UiError::UnknownBlock)
        );
    }
}
