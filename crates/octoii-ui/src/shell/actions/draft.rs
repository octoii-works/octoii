use std::{future::Future, path::PathBuf, sync::Arc};

use octara::prelude::*;
use octoii_core::{
    agent::{AgentPhase, InboxItem, MessagePart, ThreadEvent, UserMessage},
    llm::InputContent,
    view::ViewRef,
};
use octoii_runtime::{NewThread, RuntimeHandle};

use super::super::{App, Attachment, DraftFile, QueuedMessage, Section};
use crate::panel;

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
        let mut parts = Vec::new();
        if !draft.trim().is_empty() {
            parts.push(MessagePart::Content(InputContent::text(draft.clone())));
        }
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
        let queued = matches!(kind, SendKind::Queue).then(|| {
            let id = w.get(self.composer.queue_seq);
            w.set(self.composer.queue_seq, id + 1);
            let after = current
                .as_ref()
                .and_then(|state| state.events.keys().next_back().copied());
            w.update(self.composer.queued, |queued| {
                queued
                    .entry(thread.clone())
                    .or_default()
                    .push(QueuedMessage {
                        id,
                        after,
                        message: message.clone(),
                    });
            });
            id
        });
        let changed = current
            .and_then(|state| state.meta.clone())
            .is_some_and(|meta| (meta.model, meta.mode) != (model.clone(), mode));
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
                    }
                    runtime.submit(&thread, message).await.map(|_| ())
                }
            }
            .await;
            if let Err(error) = result {
                task.write(move |w| {
                    app.report(w, error);
                    if let Some(id) = queued {
                        w.mutate(app.composer.queued, |queued| {
                            let Some(entries) = queued.get_mut(&thread) else {
                                return false;
                            };
                            let count = entries.len();
                            entries.retain(|entry| entry.id != id);
                            entries.len() != count
                        });
                    }
                    app.restore_draft(w, thread, draft, references, files);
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
        if w.get(self.layout.current).as_deref() == Some(&thread)
            && w.get(self.composer.text).is_empty()
        {
            w.set(self.composer.text, draft);
        } else {
            w.update(self.composer.saved, |drafts| {
                drafts.entry(thread.clone()).or_insert(draft);
            });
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

    pub(crate) fn reconcile_queue(&self, w: &mut WriteCx<'_>, thread: &str) {
        let Some(state) = w.read(|r| self.data.thread(r, thread)) else {
            return;
        };
        use std::ops::Bound::{Excluded, Unbounded};
        w.mutate(self.composer.queued, |queued| {
            let Some(entries) = queued.get_mut(thread).filter(|entries| !entries.is_empty()) else {
                return false;
            };
            let count = entries.len();
            let start = entries.iter().map(|entry| entry.after).min().flatten();
            for (&seq, event) in state
                .events
                .range((start.map_or(Unbounded, Excluded), Unbounded))
            {
                match event.as_ref() {
                    ThreadEvent::UserMessage {
                        parts,
                        sender_device,
                        ..
                    } => {
                        if let Some(index) = entries.iter().position(|entry| {
                            entry.after.is_none_or(|watermark| seq > watermark)
                                && entry.message.sender_device == *sender_device
                                && same_parts(&entry.message.parts, parts)
                        }) {
                            entries.remove(index);
                        }
                    }
                    ThreadEvent::TurnCancelled => entries
                        .retain(|entry| entry.after.is_some_and(|watermark| seq <= watermark)),
                    _ => {}
                }
                if entries.is_empty() {
                    break;
                }
            }
            if entries.is_empty() {
                queued.remove(thread);
                return true;
            }
            let mut changed = entries.len() != count;
            if let Some(&last) = state.events.keys().next_back() {
                for entry in entries {
                    if entry.after < Some(last) {
                        entry.after = Some(last);
                        changed = true;
                    }
                }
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
                        .create_thread_in_workspace(title, model, workspace, mode)
                        .await
                }
                None => {
                    runtime
                        .create_thread(NewThread {
                            title,
                            model,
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
            let mut files = Vec::new();
            let mut failed = Vec::new();
            let mut attachment_error = None;
            for file in pending {
                match file.clone().attach(&runtime, &summary.id).await {
                    Ok(attachment) => files.push(attachment),
                    Err(error) => {
                        failed.push(file);
                        attachment_error = Some(error);
                    }
                }
            }
            task.write(|w| {
                w.set(app.composer.new_thread.text, String::new());
                w.set(app.composer.new_thread.files, failed);
                w.set(app.composer.new_thread.sending, false);
                if w.get(app.layout.current).is_none()
                    && w.get(app.layout.section) == Section::Thread
                {
                    app.select(w, &summary.id);
                }
            });
            if let Some(error) = attachment_error {
                task.write(|w| {
                    app.report(w, error);
                    app.restore_draft(w, summary.id, draft, Vec::new(), files);
                });
                return;
            }
            let mut parts = Vec::new();
            if !draft.trim().is_empty() {
                parts.push(MessagePart::Content(InputContent::text(draft.clone())));
            }
            parts.extend(
                files
                    .iter()
                    .map(|file| MessagePart::Content(file.content.clone())),
            );
            let message = UserMessage {
                parts,
                active_view: None,
                sender_device: runtime.device_id(),
            };
            if let Err(error) = runtime.submit(&summary.id, message).await {
                task.write(|w| {
                    app.report(w, error);
                    app.restore_draft(w, summary.id, draft, Vec::new(), files);
                });
            }
        });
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
