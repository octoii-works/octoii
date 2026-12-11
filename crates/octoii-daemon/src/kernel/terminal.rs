//! Interactive PTY attachment, `SizeOwner` arbitration, anti-race `expected_prompt_id` input,
//! and bounded scrollback history paging.

use std::sync::atomic::Ordering;

use octoii_core::{
    KernelError, ProcInstance, PtySize, SizeClaimMode, SizeOwnerSnapshot, TerminalAttachmentId,
    TerminalKey, TerminalRole,
};
use octoii_protocol::{RpcReply, TerminalAttached};
use octoii_stream::checkpoint::{HistoryPage, ViewportCheckpoint};
use octoii_term::{TermHandle, ViewerId, ViewerRole};

use crate::pty::{to_term_key, to_term_size};

use super::{AttachedStream, AttachmentRecord, DispatchOutcome, Microkernel, ProcBackend};

impl Microkernel {
    pub(super) async fn attach_terminal(
        &self,
        target: ProcInstance,
        role: TerminalRole,
        initial_size: Option<PtySize>,
    ) -> Result<DispatchOutcome, KernelError> {
        let (handle, stream_rx) = {
            let guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            let live = guard.procs.get(&target).ok_or_else(|| {
                KernelError::enoent(format!("proc {} not found", target.proc_id))
            })?;
            let handle = match &live.backend {
                ProcBackend::Pty(h) => h.clone(),
                ProcBackend::Pipe(_) => {
                    return Err(KernelError::eperm("operation requires PTY proc"));
                }
            };
            let rx = live
                .stream_tx
                .as_ref()
                .ok_or_else(|| KernelError::einternal("missing PTY stream broadcaster"))?
                .subscribe();
            (handle, rx)
        };
        let attachment_id =
            TerminalAttachmentId(self.next_attachment_id.fetch_add(1, Ordering::Relaxed));
        let viewer = ViewerId(attachment_id.0);
        let viewer_role = match role {
            TerminalRole::Observer => ViewerRole::Observer,
            TerminalRole::Controller => ViewerRole::Controller,
        };
        let pty_stream = handle
            .attach(viewer, viewer_role)
            .await
            .map_err(|e| KernelError::einternal(format!("PTY attach failed: {e}")))?;

        let attachment_gen = pty_stream.attachment_gen;
        let owner_epoch = pty_stream.owner_epoch;
        {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            guard.attachments.insert(
                attachment_id,
                AttachmentRecord {
                    target,
                    role,
                    attachment_gen,
                    owner_epoch,
                },
            );
        }

        let current_size = PtySize {
            cols: pty_stream.snapshot.size.cols,
            rows: pty_stream.snapshot.size.rows,
        };
        let size_owner = if role == TerminalRole::Controller
            && let Some(req_size) = initial_size
        {
            let (snap, resized) = self.runtime.claim_size(
                target.proc_id,
                attachment_id,
                true,
                SizeClaimMode::Request,
                req_size,
            )?;
            if resized && let Some(owner) = snap.owner {
                self.apply_pty_size(owner, snap.size, &handle).await?;
            }
            snap
        } else {
            SizeOwnerSnapshot {
                owner: None,
                size_epoch: 0,
                size: current_size,
            }
        };

        let modes = self
            .runtime
            .pty_pipeline(target.proc_id)
            .and_then(|pipe| pipe.lock().ok().map(|g| g.vt_modes()))
            .unwrap_or_default();
        let checkpoint = ViewportCheckpoint::build(
            pty_stream.snapshot.stream_offset,
            pty_stream.snapshot.size.cols,
            pty_stream.snapshot.size.rows,
            modes,
            &pty_stream.snapshot.ansi,
            pty_stream.snapshot.stream_offset > 0,
            0,
        );

        let attached = TerminalAttached {
            target,
            attachment_id,
            role,
            size_owner,
            checkpoint,
        };

        Ok(DispatchOutcome {
            reply: RpcReply::Attached(attached),
            stream: Some(AttachedStream {
                target,
                attachment_id,
                handle,
                stream_rx,
                _pty_attachment: pty_stream,
            }),
            events: None,
        })
    }

    pub async fn detach_terminal(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
    ) -> Result<(), KernelError> {
        let handle = self.proc_pty_handle(target)?;
        let rec = {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            guard.attachments.remove(&attachment_id)
        };
        let Some(rec) = rec else {
            return Ok(());
        };
        if let Some((snap, true)) = self.runtime.release_size(target.proc_id, attachment_id)
            && let Some(next_owner) = snap.owner
        {
            let _ = self.apply_pty_size(next_owner, snap.size, &handle).await;
        }
        let _ = handle
            .detach(ViewerId(attachment_id.0), rec.attachment_gen)
            .await;
        Ok(())
    }

    pub(super) async fn handle_terminal_input(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
        keys: Vec<TerminalKey>,
        expected_prompt_id: Option<String>,
    ) -> Result<(), KernelError> {
        let (handle, rec) = self.require_attachment(target, attachment_id)?;
        if rec.role != TerminalRole::Controller {
            return Err(KernelError::eperm("observer attachment cannot write input"));
        }
        if let Some(prompt_id) = expected_prompt_id {
            let valid = self
                .runtime
                .pty_pipeline(target.proc_id)
                .and_then(|pipe| pipe.lock().ok().map(|mut g| g.validate_prompt_click(&prompt_id)))
                .unwrap_or(false);
            if !valid {
                return Err(KernelError::erev_conflict(format!(
                    "stale or mismatched expected_prompt_id '{prompt_id}'"
                )));
            }
        } else if let Some(pipe) = self.runtime.pty_pipeline(target.proc_id)
            && let Ok(mut guard) = pipe.lock()
        {
            guard.clear_active_prompt();
        }
        let viewer = ViewerId(attachment_id.0);
        let owner_epoch = match rec.owner_epoch {
            Some(epoch) => epoch,
            None => {
                let epoch = handle
                    .set_owner(viewer, rec.attachment_gen)
                    .await
                    .map_err(|e| KernelError::einternal(e.to_string()))?;
                if let Ok(mut guard) = self.store.lock()
                    && let Some(entry) = guard.attachments.get_mut(&attachment_id)
                {
                    entry.owner_epoch = Some(epoch);
                }
                epoch
            }
        };
        let term_keys: Vec<_> = keys.into_iter().map(to_term_key).collect();
        handle
            .send_keys(viewer, rec.attachment_gen, owner_epoch, &term_keys)
            .await
            .map_err(|e| KernelError::einternal(e.to_string()))?;
        Ok(())
    }

    pub(super) async fn claim_terminal_size(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
        mode: SizeClaimMode,
        size: PtySize,
    ) -> Result<SizeOwnerSnapshot, KernelError> {
        let (handle, rec) = self.require_attachment(target, attachment_id)?;
        let writable = rec.role == TerminalRole::Controller;
        let (snapshot, resized) =
            self.runtime
                .claim_size(target.proc_id, attachment_id, writable, mode, size)?;
        if resized && let Some(owner) = snapshot.owner {
            self.apply_pty_size(owner, snapshot.size, &handle).await?;
        }
        Ok(snapshot)
    }

    pub(super) async fn release_terminal_size(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
    ) -> Result<SizeOwnerSnapshot, KernelError> {
        let (handle, _) = self.require_attachment(target, attachment_id)?;
        let snapshot = match self.runtime.release_size(target.proc_id, attachment_id) {
            Some((snap, resized)) => {
                if resized && let Some(next_owner) = snap.owner {
                    self.apply_pty_size(next_owner, snap.size, &handle).await?;
                }
                snap
            }
            None => SizeOwnerSnapshot {
                owner: None,
                size_epoch: 0,
                size: PtySize::default(),
            },
        };
        Ok(snapshot)
    }

    pub(super) fn fetch_terminal_history(
        &self,
        target: ProcInstance,
        before_line: u64,
        max_lines: u16,
    ) -> Result<HistoryPage, KernelError> {
        let handle = self.proc_pty_handle(target)?;
        let limit = usize::from(max_lines.clamp(1, 2000));
        let page = handle.fetch_scrollback(before_line, limit);
        let start_line = page.lines.first().map(|l| l.line).unwrap_or(0);
        let end_line = page.lines.last().map(|l| l.line).unwrap_or(0);
        let mut raw = Vec::new();
        for line in &page.lines {
            raw.extend_from_slice(line.ansi.as_bytes());
            raw.push(b'\n');
        }
        Ok(HistoryPage::build(
            start_line,
            end_line,
            &raw,
            page.next_before.is_some(),
        ))
    }

    async fn apply_pty_size(
        &self,
        owner: TerminalAttachmentId,
        size: PtySize,
        handle: &TermHandle,
    ) -> Result<(), KernelError> {
        let attachment_gen = {
            let guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            match guard.attachments.get(&owner) {
                Some(rec) => rec.attachment_gen,
                None => return Ok(()),
            }
        };
        let viewer = ViewerId(owner.0);
        let epoch = handle
            .set_owner(viewer, attachment_gen)
            .await
            .map_err(|e| KernelError::einternal(e.to_string()))?;
        if let Ok(mut guard) = self.store.lock()
            && let Some(rec) = guard.attachments.get_mut(&owner)
        {
            rec.owner_epoch = Some(epoch);
        }
        handle
            .resize(viewer, attachment_gen, epoch, to_term_size(size))
            .await
            .map_err(|e| KernelError::einternal(e.to_string()))?;
        Ok(())
    }
}
