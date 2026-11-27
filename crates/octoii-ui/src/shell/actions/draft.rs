use std::{
    future::Future,
    ops::Bound::{Excluded, Unbounded},
    path::PathBuf,
    sync::Arc,
};

use octara::prelude::*;
use octoii_core::{
    agent::{AgentPhase, InboxItem, MessagePart, ThreadEvent, UserMessage},
    llm::InputContent,
    view::ViewRef,
};
use octoii_runtime::{NewThread, RuntimeHandle};

use super::super::{
    App, Attachment, DraftFile, Section,
    state::{Delivery, MessagePreview, PendingMessage},
};
use crate::{bridge::Events, panel};

#[derive(Clone, Copy)]
enum SendKind {
    Send,
    Queue,
}

impl DraftFile {
    async fn attach(
        self,
        runtime: &RuntimeHandle,
        thread: &str,
    ) -> octoii_runtime::Result<Attachment> {
        let name = self.name();
        let content = match self {
            Self::Path(path) => runtime.attach_path(thread, path).await?,
            Self::Picked(file) => {
                let file = Arc::unwrap_or_clone(file);
                runtime
                    .attach_file(thread, file.name, file.media_type, file.bytes)
                    .await?
            }
        };
        Ok(Attachment { name, content })
    }
}

impl App {
    pub fn stage_ref(&self, w: &mut WriteCx<'_>, thread: &str, reference: ViewRef) {
        w.mutate(self.composer.references, |refs| {
            let refs = refs.entry(thread.to_owned()).or_default();
            if refs.contains(&reference) {
                return false;
            }
            refs.push(reference);
            true
        });
    }

    pub fn attach(&self, w: &mut WriteCx<'_>, thread: &str, path: PathBuf) {
        let runtime = self.runtime(w);
        let thread = thread.to_owned();
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let id = thread.clone();
        self.add_attachment(w, thread, name, async move {
            runtime.attach_path(&id, path).await
        });
    }

    pub fn attach_picked(&self, w: &mut WriteCx<'_>, thread: &str, file: PickedFile) {
        let runtime = self.runtime(w);
        let id = thread.to_owned();
        self.add_attachment(w, thread.to_owned(), file.name.clone(), async move {
            runtime
                .attach_file(&id, file.name, file.media_type, file.bytes)
                .await
        });
    }

    fn add_attachment(
        &self,
        w: &mut WriteCx<'_>,
        thread: String,
        name: String,
        work: impl Future<Output = octoii_runtime::Result<InputContent>> + 'static,
    ) {
        let attachments = self.composer.attachments;
        self.run(w, "Attach file", work, move |w, content| {
            w.update(attachments, |files| {
                files
                    .entry(thread)
                    .or_default()
                    .push(Attachment { name, content })
            });
        });
    }

    pub fn submit(&self, w: &mut WriteCx<'_>, thread: &str) {
        self.send(w, thread, SendKind::Send);
    }

    pub fn queue(&self, w: &mut WriteCx<'_>, thread: &str) {
        self.send(w, thread, SendKind::Queue);
    }

    fn send(&self, w: &mut WriteCx<'_>, thread: &str, kind: SendKind) {
        if w.read(|r| self.composer.preparing(r, thread)) {
            return;
        }
        let thread = thread.to_owned();
        let draft = w.get(self.composer.text);
        let references = w.read(|r| {
            r.with(self.composer.references, |refs| {
                refs.get(&thread).cloned().unwrap_or_default()
            })
        });
        let files = w.read(|r| {
            r.with(self.composer.attachments, |files| {
                files.get(&thread).cloned().unwrap_or_default()
            })
        });
        let mut parts = text_parts(&draft);
        parts.extend(references.iter().cloned().map(MessagePart::ViewRef));
        parts.extend(
            files
                .iter()
                .map(|file| MessagePart::Content(file.content.clone())),
        );
        if parts.is_empty() {
            return;
        }
        let runtime = self.runtime(w);
        let active_view = w.read(|r| panel::active_context(r, self, &thread));
        let message = UserMessage {
            parts,
            active_view,
            sender_device: runtime.device_id(),
        };
        let current = w.read(|r| self.data.thread(r, &thread));
        if current
            .as_ref()
            .is_some_and(|state| state.pending_approval.is_some())
        {
            return;
        }
        let active = current.as_ref().is_some_and(|state| {
            matches!(
                state.phase,
                AgentPhase::RunningLlm | AgentPhase::RunningTools
            )
        });
        let model = w.get(self.composer.model);
        let mode = w.get(self.composer.mode);
        let changed = current
            .as_ref()
            .and_then(|state| state.meta.as_ref())
            .is_some_and(|meta| meta.model != model || meta.mode != mode);
        let delivery = match kind {
            SendKind::Send if !active && changed => Delivery::Preparing,
            SendKind::Send => Delivery::Sending(message.sender_device),
            SendKind::Queue => Delivery::Queued(message.sender_device),
        };
        let id = self.track_message(
            w,
            &thread,
            tail(&runtime, &thread),
            message.parts.clone(),
            Vec::new(),
            delivery,
        );
        w.set(self.composer.text, String::new());
        w.mutate(self.composer.references, |stored| {
            stored.remove(&thread).is_some()
        });
        w.mutate(self.composer.attachments, |stored| {
            stored.remove(&thread).is_some()
        });
        let app = *self;
        w.spawn_in(self.scope, "Send message", move |task| async move {
            let result = async {
                if matches!(kind, SendKind::Queue) {
                    runtime
                        .queue(&thread, InboxItem::SubmitMessage(message))
                        .await
                } else if active {
                    runtime.steer(&thread, message).await.map(|_| ())
                } else {
                    if changed {
                        runtime.configure_thread(&thread, model, mode).await?;
                        task.write(|w| app.mark_sending(w, &runtime, &thread, id, &message));
                    }
                    runtime.submit(&thread, message).await.map(|_| ())
                }
            }
            .await;
            if let Err(error) = result {
                task.write(move |w| {
                    app.report(w, error);
                    if app.rollback_message(w, &runtime, &thread, id) {
                        app.restore_draft(w, thread, draft, references, files);
                    }
                });
            }
        });
    }

    fn restore_draft(
        &self,
        w: &mut WriteCx<'_>,
        thread: String,
        draft: String,
        references: Vec<ViewRef>,
        files: Vec<Attachment>,
    ) {
        if !draft.is_empty() {
            if w.get(self.layout.current).as_deref() == Some(&thread) {
                w.update(self.composer.text, |text| restore_text(text, &draft));
            } else {
                w.update(self.composer.saved, |drafts| {
                    restore_text(drafts.entry(thread.clone()).or_default(), &draft);
                });
            }
        }
        if !references.is_empty() {
            w.update(self.composer.references, |stored| {
                stored.entry(thread.clone()).or_default().extend(references)
            });
        }
        if !files.is_empty() {
            w.update(self.composer.attachments, |stored| {
                stored.entry(thread).or_default().extend(files)
            });
        }
    }

    fn track_message(
        &self,
        w: &mut WriteCx<'_>,
        thread: &str,
        after: Option<u64>,
        parts: Vec<MessagePart>,
        files: Vec<String>,
        delivery: Delivery,
    ) -> u64 {
        let id = w.get(self.composer.send_seq);
        w.set(self.composer.send_seq, id + 1);
        w.update(self.composer.pending, |pending| {
            pending
                .entry(thread.to_owned())
                .or_default()
                .push(PendingMessage {
                    after,
                    preview: MessagePreview {
                        id,
                        parts: parts.into(),
                        files,
                    },
                    delivery,
                });
        });
        id
    }

    fn mark_sending(
        &self,
        w: &mut WriteCx<'_>,
        runtime: &RuntimeHandle,
        thread: &str,
        id: u64,
        message: &UserMessage,
    ) {
        let after = tail(runtime, thread);
        w.update(self.composer.pending, |pending| {
            if let Some(entry) = pending
                .get_mut(thread)
                .and_then(|entries| entries.iter_mut().find(|entry| entry.preview.id == id))
            {
                entry.after = after;
                entry.delivery = Delivery::Sending(message.sender_device);
                if !entry.preview.files.is_empty() {
                    entry.preview.parts = message.parts.clone().into();
                    entry.preview.files.clear();
                }
            }
        });
    }

    fn rollback_message(
        &self,
        w: &mut WriteCx<'_>,
        runtime: &RuntimeHandle,
        thread: &str,
        id: u64,
    ) -> bool {
        let snapshot = runtime.reactive().snapshot();
        w.mutate(self.composer.pending, |pending| {
            let Some(entries) = pending.get_mut(thread) else {
                return false;
            };
            // The runtime may already have the durable event while the UI bridge is catching up.
            // Leave the optimistic row in place until the transcript receives that event.
            if let Some(state) = snapshot.threads.get(thread) {
                let mut remaining = entries.clone();
                reconcile(&mut remaining, &state.events);
                if !remaining.iter().any(|entry| entry.preview.id == id) {
                    return false;
                }
            }
            let count = entries.len();
            entries.retain(|entry| entry.preview.id != id);
            let changed = entries.len() != count;
            if entries.is_empty() {
                pending.remove(thread);
            }
            changed
        })
    }

    pub(in crate::shell) fn reconcile_messages(
        &self,
        w: &mut WriteCx<'_>,
        thread: &str,
        events: &Events,
    ) {
        w.mutate(self.composer.pending, |pending| {
            let Some(entries) = pending.get_mut(thread) else {
                return false;
            };
            let changed = reconcile(entries, events);
            if entries.is_empty() {
                pending.remove(thread);
            }
            changed
        });
    }

    pub(crate) fn send_new(&self, w: &mut WriteCx<'_>) {
        if w.get(self.composer.new_thread.sending) {
            return;
        }
        let draft = w.get(self.composer.new_thread.text);
        let pending = w.get(self.composer.new_thread.files);
        let model = w.get(self.composer.new_thread.model);
        let mode = w.get(self.composer.new_thread.mode);
        let workspace = w.get(self.composer.workspace);
        if (draft.trim().is_empty() && pending.is_empty()) || model.trim().is_empty() {
            return;
        }
        let title = draft_title(&draft, pending.first());
        w.set(self.composer.new_thread.sending, true);
        let runtime = self.runtime(w);
        let app = *self;
        w.spawn_in(self.scope, "Start thread", move |task| async move {
            let created = match workspace {
                Some(workspace) => {
                    runtime
                        .create_thread_in_workspace(title, model.clone(), workspace, mode)
                        .await
                }
                None => {
                    runtime
                        .create_thread(NewThread {
                            title,
                            model: model.clone(),
                            mode,
                            workspace: None,
                        })
                        .await
                }
            };
            let summary = match created {
                Ok(summary) => summary,
                Err(error) => {
                    task.write(|w| {
                        w.set(app.composer.new_thread.sending, false);
                        app.report(w, error);
                    });
                    return;
                }
            };
            let thread = summary.id;
            let mut parts = text_parts(&draft);
            let sender = runtime.device_id();
            let delivery = if pending.is_empty() {
                Delivery::Sending(sender)
            } else {
                Delivery::Preparing
            };
            let Some(id) = task.write(|w| {
                let id = app.track_message(
                    w,
                    &thread,
                    tail(&runtime, &thread),
                    parts.clone(),
                    pending.iter().map(DraftFile::name).collect(),
                    delivery,
                );
                w.set(app.composer.new_thread.text, String::new());
                w.set(app.composer.new_thread.files, Vec::new());
                w.set(app.composer.new_thread.sending, false);
                if w.get(app.layout.current).is_none()
                    && w.get(app.layout.section) == Section::Thread
                {
                    app.select(w, &thread);
                    w.set(app.composer.model, model);
                    w.set(app.composer.mode, mode);
                    w.set(app.composer.workspace, summary.workspace_id);
                }
                id
            }) else {
                return;
            };
            let mut files = Vec::new();
            let mut failed = Vec::new();
            let mut attachment_error = None;
            for file in pending {
                match file.clone().attach(&runtime, &thread).await {
                    Ok(attachment) => files.push(attachment),
                    Err(error) => {
                        failed.push(file);
                        attachment_error = Some(error);
                    }
                }
            }
            if let Some(error) = attachment_error {
                task.write(|w| {
                    app.report(w, error);
                    if app.rollback_message(w, &runtime, &thread, id) {
                        w.update(app.composer.new_thread.files, |files| files.extend(failed));
                        app.restore_draft(w, thread, draft, Vec::new(), files);
                    }
                });
                return;
            }
            parts.extend(
                files
                    .iter()
                    .map(|file| MessagePart::Content(file.content.clone())),
            );
            let message = UserMessage {
                parts,
                active_view: None,
                sender_device: sender,
            };
            if !files.is_empty() {
                task.write(|w| app.mark_sending(w, &runtime, &thread, id, &message));
            }
            if let Err(error) = runtime.submit(&thread, message).await {
                task.write(|w| {
                    app.report(w, error);
                    if app.rollback_message(w, &runtime, &thread, id) {
                        app.restore_draft(w, thread, draft, Vec::new(), files);
                    }
                });
            }
        });
    }
}

fn tail(runtime: &RuntimeHandle, thread: &str) -> Option<u64> {
    runtime
        .reactive()
        .snapshot()
        .threads
        .get(thread)?
        .events
        .last_key_value()
        .map(|(&seq, _)| seq)
}

fn reconcile(entries: &mut Vec<PendingMessage>, events: &Events) -> bool {
    if entries.is_empty() {
        return false;
    }
    let start = entries.iter().map(|entry| entry.after).min().flatten();
    let count = entries.len();
    for (&seq, event) in events.range((start.map_or(Unbounded, Excluded), Unbounded)) {
        match event.as_ref() {
            ThreadEvent::UserMessage {
                parts,
                sender_device,
                ..
            } => {
                if let Some(index) = entries.iter().position(|entry| {
                    let (Delivery::Sending(sender) | Delivery::Queued(sender)) = entry.delivery
                    else {
                        return false;
                    };
                    entry.after.is_none_or(|after| seq > after)
                        && sender == *sender_device
                        && same_parts(&entry.preview.parts, parts)
                }) {
                    entries.remove(index);
                }
            }
            ThreadEvent::TurnCancelled => entries.retain(|entry| {
                entry.delivery == Delivery::Preparing
                    || entry.after.is_some_and(|after| seq <= after)
            }),
            _ => {}
        }
        if entries.is_empty() {
            return true;
        }
    }
    let mut changed = entries.len() != count;
    if let Some((&last, _)) = events.last_key_value() {
        for entry in entries {
            if entry.after < Some(last) {
                entry.after = Some(last);
                changed = true;
            }
        }
    }
    changed
}

fn restore_text(text: &mut String, draft: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(draft);
}

fn text_parts(draft: &str) -> Vec<MessagePart> {
    if draft.trim().is_empty() {
        Vec::new()
    } else {
        vec![MessagePart::Content(InputContent::text(draft))]
    }
}

fn same_parts(left: &[MessagePart], right: &[MessagePart]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| match (left, right) {
                (MessagePart::Content(left), MessagePart::Content(right)) => left == right,
                (MessagePart::ViewRef(left), MessagePart::ViewRef(right)) => left == right,
                _ => false,
            })
}

fn draft_title(draft: &str, file: Option<&DraftFile>) -> String {
    let line = draft
        .trim()
        .lines()
        .next()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .or_else(|| file.map(DraftFile::name))
        .unwrap_or_else(|| "New thread".into());
    line.char_indices().nth(68).map_or_else(
        || line.clone(),
        |(end, _)| format!("{}…", line[..end].trim_end()),
    )
}

#[cfg(test)]
mod tests {
    use octoii_runtime::DeviceId;

    use super::*;

    fn device(byte: u8) -> DeviceId {
        DeviceId([byte; 32])
    }

    fn pending(id: u64, after: Option<u64>, message: &str, delivery: Delivery) -> PendingMessage {
        PendingMessage {
            after,
            preview: MessagePreview {
                id,
                parts: text_parts(message).into(),
                files: Vec::new(),
            },
            delivery,
        }
    }

    fn user_event(sender_device: DeviceId, message: &str) -> Arc<ThreadEvent> {
        Arc::new(ThreadEvent::UserMessage {
            parts: text_parts(message),
            active_view: None,
            sender_device,
        })
    }

    #[test]
    fn repeated_sends_consume_one_new_matching_receipt_each() {
        let sender = device(1);
        let mut entries = vec![
            pending(1, Some(5), "same", Delivery::Sending(sender)),
            pending(2, Some(5), "same", Delivery::Queued(sender)),
            pending(3, Some(5), "same", Delivery::Sending(sender)),
        ];
        let mut events = Arc::new(
            [
                (5, user_event(sender, "same")),
                (6, user_event(device(2), "same")),
                (7, user_event(sender, "different")),
                (8, user_event(sender, "same")),
            ]
            .into(),
        );

        assert!(reconcile(&mut entries, &events));
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.preview.id)
                .collect::<Vec<_>>(),
            [2, 3]
        );
        assert!(!reconcile(&mut entries, &events));

        Arc::make_mut(&mut events).insert(9, user_event(sender, "same"));
        assert!(reconcile(&mut entries, &events));
        assert_eq!(entries[0].preview.id, 3);

        Arc::make_mut(&mut events).insert(10, user_event(sender, "same"));
        assert!(reconcile(&mut entries, &events));
        assert!(entries.is_empty());
    }

    #[test]
    fn cancellation_retires_submitted_inputs_only() {
        let sender = device(1);
        let mut entries = vec![
            pending(1, None, "first", Delivery::Sending(sender)),
            pending(2, None, "second", Delivery::Queued(sender)),
            pending(3, None, "third", Delivery::Preparing),
            pending(4, Some(2), "fourth", Delivery::Sending(sender)),
        ];
        let events = Arc::new([(2, Arc::new(ThreadEvent::TurnCancelled))].into());
        assert!(reconcile(&mut entries, &events));
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.preview.id)
                .collect::<Vec<_>>(),
            [3, 4]
        );
    }

    #[test]
    fn restoring_a_failed_message_preserves_new_draft_text() {
        let mut text = "another thought".to_owned();
        restore_text(&mut text, "original message");
        assert_eq!(text, "another thought\n\noriginal message");
    }
}
