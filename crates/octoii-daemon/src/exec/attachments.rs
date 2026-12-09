//! File input for the authenticated native composer.

use bytes::Bytes;
use octoii_ai::host::NoSuchFile;
use octoii_protocol::attachments::ComposerAttachment;
use octoii_runtime::llm::{FileRef, Files, InputContent, Model};

use super::*;

impl ProcManager {
    pub(crate) async fn send_attachments(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> Result<SyscallReply> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        if attachments.is_empty() {
            return Err(GateError::InvalidRequest("No attachments were selected.".into()).into());
        }
        let mut state = ExecContext::clone(&self.state);
        let now = self.now();
        state.authorize_composer(principal, target, Operation::SendProc, now)?;
        let session = state.kernel.proc(target)?.session_id;
        state
            .kernel
            .authorize(principal, Operation::WriteArtifact(session), now)?;
        let paths: Vec<_> = attachments.iter().map(ComposerAttachment::name).collect();
        state
            .check_proc_policy(
                principal,
                target,
                Operation::SendProc(target),
                "proc.send",
                &paths,
            )
            .await?;
        state.refresh(target, now).await?;
        let record = state.kernel.proc(target)?;
        if record.state != ProcState::Idle || state.kernel.is_stopping(target) {
            return Err(GateError::InvalidTransition.into());
        }
        let model = state.executions.driver(target, |driver| match driver {
            Some(StructuredProc::Idle(driver)) if !driver.is_closed() => Ok(driver.model.clone()),
            Some(StructuredProc::Idle(_)) => Ok(None),
            _ => Err(GateError::InvalidTransition),
        })?;
        let model = model
            .as_ref()
            .and_then(BuiltinModel::selected_model)
            .filter(|_| record.driver == DriverKind::Builtin)
            .ok_or_else(|| {
                GateError::Unsupported("Attachments require an idle Builtin agent.".into())
            })?;
        let attachments = Arc::new(RunAttachments::prepare(attachments, &model)?);
        state
            .start_composer_run(target, &text, now, attachments)
            .await?;
        Ok(SyscallReply::Sent(SendReceipt::Queued))
    }
}

pub(super) struct RunAttachments {
    files: Vec<(FileRef, Bytes)>,
}

impl RunAttachments {
    fn prepare(attachments: Vec<ComposerAttachment>, model: &Model) -> Result<Self> {
        ComposerAttachment::validate(&attachments)
            .map_err(|error| GateError::InvalidRequest(error.to_string()))?;
        let mut images = 0;
        let mut files = Vec::with_capacity(attachments.len());
        for attachment in attachments {
            let media_type = attachment.media_type().ok_or_else(|| {
                GateError::InvalidRequest("Unsupported attachment format.".into())
            })?;
            if media_type.starts_with("image/") {
                images += 1;
                if !model.reads_images
                    || model.limits.images.is_some_and(|limit| images > limit)
                    || model
                        .limits
                        .image_bytes
                        .is_some_and(|limit| attachment.bytes().len() as u64 > limit)
                {
                    return Err(GateError::Unsupported(
                        "The selected model cannot accept these images.".into(),
                    )
                    .into());
                }
            } else if media_type != "text/plain" && !model.reads_files {
                return Err(GateError::Unsupported(
                    "The selected model cannot accept this file type.".into(),
                )
                .into());
            }
            let digest = blake3::hash(attachment.bytes());
            let (name, bytes) = attachment.into_parts();
            files.push((
                FileRef {
                    reference: format!("blake3:{digest}"),
                    media_type: media_type.into(),
                    filename: Some(name),
                },
                Bytes::from(bytes),
            ));
        }
        Ok(Self { files })
    }

    pub(super) fn content(&self, prompt: String) -> Vec<InputContent> {
        let mut content = Vec::with_capacity(1 + self.files.len());
        if !prompt.trim().is_empty() {
            content.push(InputContent::text(prompt));
        }
        content.extend(self.files.iter().map(|(file, _)| {
            let file = file.clone();
            if file.media_type.starts_with("image/") {
                InputContent::InputImage {
                    file,
                    detail: Default::default(),
                }
            } else {
                InputContent::InputFile { file }
            }
        }));
        content
    }

    pub(super) fn artifacts(&self) -> Vec<(String, Bytes)> {
        self.files
            .iter()
            .map(|(file, bytes)| {
                (
                    file.filename.clone().expect("composer file name"),
                    bytes.clone(),
                )
            })
            .collect()
    }
}

impl Files for RunAttachments {
    fn read(&self, reference: &str) -> std::result::Result<Bytes, NoSuchFile> {
        self.files
            .iter()
            .find(|(file, _)| file.reference == reference)
            .map(|(_, bytes)| bytes.clone())
            .ok_or_else(|| NoSuchFile("attachment".into()))
    }
}
