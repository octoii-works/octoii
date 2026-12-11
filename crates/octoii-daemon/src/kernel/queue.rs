//! Durable per-Session / per-Proc delivery queue (`proc.send`, `queue.*`) and background drainer.

use octoii_core::{
    ActorId, DeliveryMode, KernelError, KernelEventKind, MAX_QUEUE_TEXT_BYTES,
    MAX_SESSION_QUEUE_ITEMS, ProcId, ProcInstance, QueueItem, QueueItemId, QueueItemStatus,
    SessionId, SessionStatus, format_attributed_text, format_pty_injection,
    sanitize_untrusted_text,
};
use octoii_protocol::{ProcStateView, SendProcMessageRequest};

use super::{Microkernel, ProcBackend, record_idem};

impl Microkernel {
    /// Returns `(allowed, bracketed_paste)` for immediate PTY delivery on `proc_id`.
    ///
    /// Delivery is paused whenever the PTY is inside Alt-Screen (`?1049h`) without having
    /// explicitly declared `OSC 7501 state=idle`.
    pub fn can_deliver_to_pty(&self, proc_id: ProcId) -> (bool, bool) {
        let Some(pipeline) = self.runtime.pty_pipeline(proc_id) else {
            return (true, false);
        };
        let Ok(guard) = pipeline.lock() else {
            return (false, false);
        };
        let allowed = !(guard.in_alt_screen() && !guard.is_explicitly_idle());
        (allowed, guard.bracketed_paste())
    }

    pub(super) async fn send_proc_message(
        &self,
        req: SendProcMessageRequest,
        actor: ActorId,
    ) -> Result<QueueItem, KernelError> {
        let now = self.clock.now_ms();
        let idem_key = req
            .idempotency_key
            .as_ref()
            .map(|key| format!("{}:{key}", req.session_id));

        let (item, live_target) = {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            if let Some(key) = idem_key.as_deref()
                && let Some(cached) = guard.send_idem.get(key)
            {
                return Ok(cached.clone());
            }
            let session = guard.sessions.get(&req.session_id).ok_or_else(|| {
                KernelError::enoent(format!("session {} not found", req.session_id))
            })?;
            if session.status == SessionStatus::Deleted {
                return Err(KernelError::eperm(
                    "cannot send message inside deleted session",
                ));
            }
            if req.text.len() > MAX_QUEUE_TEXT_BYTES {
                return Err(KernelError::enospc(format!(
                    "message text length {} exceeds MAX_QUEUE_TEXT_BYTES ({MAX_QUEUE_TEXT_BYTES})",
                    req.text.len()
                )));
            }
            if let Some(inst) = req.target
                && let Some(live) = guard.procs.get(&inst)
                && live.view.session_id != req.session_id
            {
                return Err(KernelError::eperm(
                    "target proc belongs to a different session",
                ));
            }

            let sanitized = sanitize_untrusted_text(&req.text);
            if sanitized.is_empty() {
                return Err(KernelError::eperm("message text is empty after sanitization"));
            }

            if req.mode == DeliveryMode::Coalesce {
                let updated_opt = if let Some(existing) = guard.queue.iter_mut().rfind(|item| {
                    item.session_id == req.session_id
                        && item.target == req.target
                        && item.sender == actor
                        && item.status == QueueItemStatus::Queued
                }) {
                    let combined_len = existing.text.len() + 1 + sanitized.len();
                    if combined_len > MAX_QUEUE_TEXT_BYTES {
                        return Err(KernelError::enospc(format!(
                            "coalesced message text length {combined_len} exceeds MAX_QUEUE_TEXT_BYTES ({MAX_QUEUE_TEXT_BYTES})"
                        )));
                    }
                    let mut updated = existing.clone();
                    updated.text.push('\n');
                    updated.text.push_str(&sanitized);
                    self.persistence.save_queue_item(&updated).map_err(|e| {
                        KernelError::einternal(format!("persist queue item failed: {e}"))
                    })?;
                    *existing = updated.clone();
                    Some(updated)
                } else {
                    None
                };
                if let Some(updated) = updated_opt {
                    if let Some(key) = idem_key {
                        record_idem(&mut guard.send_idem, key, updated.clone());
                    }
                    return Ok(updated);
                }
            }

            let queued_count = guard
                .queue
                .iter()
                .filter(|item| {
                    item.session_id == req.session_id && item.status == QueueItemStatus::Queued
                })
                .count();
            if queued_count >= MAX_SESSION_QUEUE_ITEMS {
                return Err(KernelError::enospc(format!(
                    "session {} pending queue limit ({MAX_SESSION_QUEUE_ITEMS}) exceeded",
                    req.session_id
                )));
            }

            let force_attribute = req.attribute_sender || actor != self.node.root_actor();
            let item = QueueItem {
                id: QueueItemId(rand::random()),
                session_id: req.session_id,
                target: req.target,
                sender: actor,
                text: sanitized,
                mode: req.mode,
                status: QueueItemStatus::Queued,
                created_ms: now,
                delivered_ms: None,
                attribute_sender: force_attribute,
            };
            self.persistence
                .save_queue_item(&item)
                .map_err(|e| KernelError::einternal(format!("persist queue item failed: {e}")))?;

            match req.mode {
                DeliveryMode::Steer => {
                    if let Some(pos) = guard.queue.iter().position(|q| {
                        q.session_id == req.session_id && q.status == QueueItemStatus::Queued
                    }) {
                        guard.queue.insert(pos, item.clone());
                    } else {
                        guard.queue.push(item.clone());
                    }
                }
                DeliveryMode::Enqueue | DeliveryMode::Coalesce => {
                    guard.queue.push(item.clone());
                }
            }
            if let Some(key) = idem_key.as_ref() {
                record_idem(&mut guard.send_idem, key.clone(), item.clone());
            }

            let live_target = req.target.and_then(|inst| {
                guard
                    .procs
                    .get(&inst)
                    .filter(|live| matches!(live.view.state, ProcStateView::Running))
                    .and_then(|live| match &live.backend {
                        ProcBackend::Pty(_) => Some(inst),
                        ProcBackend::Pipe(_) => None,
                    })
            });
            (item, live_target)
        };

        self.runtime.events().publish(
            now,
            actor,
            Some(item.session_id),
            KernelEventKind::QueueEnqueued {
                session_id: item.session_id,
                target: item.target,
                item_id: item.id.0,
            },
        );

        if let Some(inst) = live_target {
            self.drain_queue_for_proc(item.session_id, inst).await;
            if let Ok(mut guard) = self.store.lock()
                && let Some(current) = guard.queue.iter().find(|q| q.id == item.id).cloned()
            {
                if let Some(key) = idem_key {
                    record_idem(&mut guard.send_idem, key, current.clone());
                }
                return Ok(current);
            }
        }

        Ok(item)
    }

    /// Drains all pending (`Queued`) messages targeted at `inst` (or session-wide `None`)
    /// whenever `inst` is a live PTY permitted to receive input (not in un-idled Alt-Screen).
    pub(super) async fn drain_queue_for_proc(&self, session_id: SessionId, inst: ProcInstance) {
        let handle = {
            let Ok(mut guard) = self.store.lock() else {
                return;
            };
            if !guard.draining_procs.insert(inst) {
                return;
            }
            let handle = guard
                .procs
                .get(&inst)
                .filter(|live| {
                    live.view.session_id == session_id
                        && matches!(live.view.state, ProcStateView::Running)
                })
                .and_then(|live| match &live.backend {
                    ProcBackend::Pty(h) => Some(h.clone()),
                    ProcBackend::Pipe(_) => None,
                });
            match handle {
                Some(h) => h,
                None => {
                    guard.draining_procs.remove(&inst);
                    return;
                }
            }
        };

        loop {
            let (allowed, bracketed_paste) = self.can_deliver_to_pty(inst.proc_id);
            if !allowed {
                break;
            }
            let next_item = {
                let Ok(guard) = self.store.lock() else {
                    break;
                };
                guard
                    .queue
                    .iter()
                    .find(|q| {
                        q.session_id == session_id
                            && q.status == QueueItemStatus::Queued
                            && (q.target == Some(inst) || q.target.is_none())
                    })
                    .cloned()
            };
            let Some(item) = next_item else {
                break;
            };

            let payload_text = if item.attribute_sender {
                format_attributed_text(item.sender, &item.text)
            } else {
                item.text.clone()
            };
            let bytes = format_pty_injection(&payload_text, bracketed_paste);
            if handle.write_query_response(bytes).await.is_err() {
                break;
            }

            let delivered_now = self.clock.now_ms();
            let newly_delivered = {
                let Ok(mut guard) = self.store.lock() else {
                    break;
                };
                let mut changed = None;
                if let Some(entry) = guard.queue.iter_mut().find(|q| q.id == item.id)
                    && entry.status == QueueItemStatus::Queued
                {
                    let mut delivered = entry.clone();
                    delivered.status = QueueItemStatus::Delivered;
                    delivered.delivered_ms = Some(delivered_now);
                    if self.persistence.save_queue_item(&delivered).is_ok() {
                        *entry = delivered.clone();
                        changed = Some(delivered);
                    }
                }
                changed
            };
            if let Some(delivered) = newly_delivered {
                self.runtime.events().publish(
                    delivered_now,
                    delivered.sender,
                    Some(delivered.session_id),
                    KernelEventKind::QueueDelivered {
                        session_id: delivered.session_id,
                        target: inst,
                        item_id: delivered.id.0,
                    },
                );
            } else {
                break;
            }
        }

        if let Ok(mut guard) = self.store.lock() {
            guard.draining_procs.remove(&inst);
        }
    }

    pub(super) fn list_queue(
        &self,
        session_id: SessionId,
        target: Option<ProcInstance>,
        pending_only: bool,
    ) -> Result<Vec<QueueItem>, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        Ok(guard
            .queue
            .iter()
            .filter(|item| {
                item.session_id == session_id
                    && target.is_none_or(|t| item.target == Some(t))
                    && (!pending_only || item.status == QueueItemStatus::Queued)
            })
            .cloned()
            .collect())
    }

    pub(super) fn cancel_queue_item(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<QueueItem, KernelError> {
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        let entry = guard
            .queue
            .iter_mut()
            .find(|item| item.session_id == session_id && item.id == item_id)
            .ok_or_else(|| KernelError::enoent(format!("queue item {item_id} not found")))?;
        if entry.status != QueueItemStatus::Queued {
            return Err(KernelError::ebusy("queue item is not pending"));
        }
        let mut updated = entry.clone();
        updated.status = QueueItemStatus::Cancelled;
        self.persistence
            .save_queue_item(&updated)
            .map_err(|e| KernelError::einternal(format!("persist cancelled queue item failed: {e}")))?;
        *entry = updated.clone();
        Ok(updated)
    }

    pub(super) fn clear_queue(
        &self,
        session_id: SessionId,
        target: Option<ProcInstance>,
    ) -> Result<u32, KernelError> {
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        let mut cleared: u32 = 0;
        for entry in &mut guard.queue {
            if entry.session_id == session_id
                && entry.status == QueueItemStatus::Queued
                && target.is_none_or(|t| entry.target == Some(t))
            {
                let mut updated = entry.clone();
                updated.status = QueueItemStatus::Cancelled;
                self.persistence.save_queue_item(&updated).map_err(|e| {
                    KernelError::einternal(format!("persist cleared queue item failed: {e}"))
                })?;
                *entry = updated;
                cleared = cleared.saturating_add(1);
            }
        }
        Ok(cleared)
    }
}
