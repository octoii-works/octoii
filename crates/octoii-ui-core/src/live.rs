//! Live presentation for the selected thread, shared by the transcript and its views.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use octara::{
    prelude::*,
    runtime::{ScopedState, TextStreamError, TextStreamOp, TextStreamSink},
};
use octoii_client::{Error, RuntimeHandle};
use octoii_core::stream::{
    LiveEnvelope, LiveEvent, LiveRecvError, LiveSnapshot, LiveSubscription, TERMINAL_BUFFER_LIMIT,
    TerminalTail,
};

use crate::App;

const RETRY_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Position {
    generation: Option<u64>,
    sequence: u64,
}

impl Position {
    fn covers(self, position: Self) -> bool {
        position.sequence <= self.sequence
            || matches!((position.generation, self.generation), (Some(active), Some(done)) if active <= done)
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct TerminalStreamState {
    pub bytes: Arc<VecDeque<u8>>,
    pub offset: u64,
}

impl TerminalStreamState {
    fn append(&mut self, data: &[u8]) {
        self.offset = self.offset.saturating_add(data.len() as u64);
        let bytes = Arc::make_mut(&mut self.bytes);
        let tail = &data[data.len().saturating_sub(TERMINAL_BUFFER_LIMIT)..];
        let discard = (bytes.len() + tail.len()).saturating_sub(TERMINAL_BUFFER_LIMIT);
        bytes.drain(..discard);
        bytes.extend(tail);
    }
}

impl From<TerminalTail> for TerminalStreamState {
    fn from(tail: TerminalTail) -> Self {
        Self {
            bytes: Arc::new(tail.bytes.into()),
            offset: tail.offset,
        }
    }
}

#[derive(Clone, Copy)]
pub struct ThreadLiveHub {
    thread: Signal<Option<String>>,
    active: Signal<Option<Position>>,
    text_ingress: TextIngress,
    reasoning_ingress: TextIngress,
    pub text_buffer: TextBuffer,
    pub reasoning_buffer: TextBuffer,
    pub text_finished: Signal<bool>,
    pub reasoning_finished: Signal<bool>,
    pub has_reasoning: Memo<bool>,
    pub tools: StateList<String, String>,
    pub terminals: StateList<String, TerminalStreamState>,
    pub has_live: Memo<bool>,
}

#[derive(Clone, Copy)]
struct TextIngress {
    buffer: TextBuffer,
    sink: ScopedState<TextStreamSink>,
}

impl TextIngress {
    fn new(b: &mut BuildCx<'_>, capacity: usize) -> Self {
        let buffer = b.text_buffer("");
        let sink = b.text_stream(buffer, capacity);
        Self {
            buffer,
            sink: b.alloc_scoped_state(sink),
        }
    }

    fn edit(self, w: &mut WriteCx<'_>, op: TextStreamOp) -> Result<(), TextStreamError> {
        let resets = !matches!(op, TextStreamOp::Append(_));
        let sink = w.scoped_state_mut(self.sink).expect("thread text ingress");
        let queued = match op {
            TextStreamOp::Append(text) => sink.try_send(text),
            TextStreamOp::Clear => sink.try_clear(),
            TextStreamOp::Replace(text) => sink.try_replace(text),
        };
        match queued {
            Err(TextStreamError::Full(op)) => {
                w.drain_text_stream(self.buffer);
                apply_text_op(w, self.buffer, op);
                Ok(())
            }
            Ok(()) if resets => {
                // Publish the reset and the new turn's visibility in one write.
                w.drain_text_stream(self.buffer);
                Ok(())
            }
            result => result,
        }
    }
}

impl ThreadLiveHub {
    fn new(b: &mut BuildCx<'_>, capacity: usize) -> Self {
        let text_ingress = TextIngress::new(b, capacity);
        let reasoning_ingress = TextIngress::new(b, capacity);
        let text_buffer = text_ingress.buffer;
        let reasoning_buffer = reasoning_ingress.buffer;
        let text_finished = b.signal(true);
        let reasoning_finished = b.signal(true);
        let has_reasoning = b.memo(move |r| r.with_text(reasoning_buffer, |text| !text.is_empty()));
        let tools = b.list();
        Self {
            thread: b.signal(None),
            active: b.signal(None),
            text_ingress,
            reasoning_ingress,
            text_buffer,
            reasoning_buffer,
            text_finished,
            reasoning_finished,
            has_reasoning,
            tools,
            terminals: b.list(),
            has_live: b.memo(move |r| {
                (!r.get(text_finished) && r.with_text(text_buffer, |text| !text.is_empty()))
                    || (!r.get(reasoning_finished) && r.get(has_reasoning))
                    || r.len(tools) != 0
            }),
        }
    }

    pub fn bind(b: &mut BuildCx<'_>, app: App, runtime: RuntimeHandle) -> Self {
        let hub = Self::new(b, 256);
        let committed = b.memo(move |r| {
            r.get(app.layout.current)
                .and_then(|id| app.data.thread(r, &id))
                .map(|thread| Position {
                    generation: thread.committed_generation,
                    sequence: thread.committed_watermark,
                })
                .unwrap_or_default()
        });
        b.watch(
            move |r| r.get(committed),
            move |w, committed, _| hub.reconcile_turn(w, *committed),
        );
        let mut subscription = None;
        b.watch(
            move |r| r.get(app.layout.current),
            move |w, thread, _| {
                if let Some(task) = subscription.take() {
                    w.cancel_task(task);
                    hub.finish_turn(w);
                    w.reconcile_list(hub.terminals, Vec::new());
                }
                w.set_if_changed(hub.thread, thread.clone());
                let Some(thread) = thread.clone() else { return };
                let runtime = runtime.clone();
                subscription = Some(w.spawn("Thread live stream", move |task| {
                    hub.receive(task, app, runtime, thread, committed)
                }));
            },
        );
        hub
    }

    async fn receive(
        self,
        task: TaskCx,
        app: App,
        runtime: RuntimeHandle,
        thread: String,
        committed: Memo<Position>,
    ) {
        loop {
            let LiveSubscription {
                snapshot,
                mut receiver,
            } = match runtime.subscribe_live(&thread).await {
                Ok(subscription) => subscription,
                Err(Error::RuntimeStopped | Error::UnknownThread(_)) => return,
                Err(Error::DaemonUnavailable(_) | Error::Io(_)) => {
                    task.sleep(RETRY_DELAY).await;
                    continue;
                }
                Err(error) => {
                    task.write(|w| app.report(w, error));
                    return;
                }
            };
            let mut sequence = snapshot.sequence;
            let bus_commit = Position {
                generation: snapshot.committed_generation,
                sequence: snapshot.committed_watermark,
            };
            if !matches!(
                task.write(|w| {
                    let durable = w.get(committed);
                    self.seed(w, snapshot, durable, bus_commit)
                }),
                Some(Ok(()))
            ) {
                return;
            }
            let stopped = loop {
                let envelope = match receiver.recv_envelope().await {
                    Ok(envelope) if envelope.sequence > sequence => envelope,
                    Ok(_) => continue,
                    Err(error) => break error,
                };
                sequence = envelope.sequence;
                if !matches!(
                    task.write(|w| {
                        let durable = w.get(committed);
                        self.apply(w, envelope, durable, bus_commit)
                    }),
                    Some(Ok(()))
                ) {
                    return;
                }
            };
            drop(receiver);
            if !matches!(stopped, LiveRecvError::Lagged(_)) {
                task.sleep(RETRY_DELAY).await;
            }
        }
    }

    pub fn owns(self, r: &mut ReadCx<'_>, thread: &str) -> bool {
        // New views may mount before the selection watcher clears the previous buffers.
        r.with(self.thread, |owner| owner.as_deref() == Some(thread))
    }

    fn seed(
        self,
        w: &mut WriteCx<'_>,
        snapshot: LiveSnapshot,
        durable: Position,
        bus_commit: Position,
    ) -> Result<(), TextStreamError> {
        w.reconcile_list(
            self.terminals,
            snapshot
                .terminals
                .into_iter()
                .map(|(id, tail)| (id, tail.into()))
                .collect(),
        );
        let position = Position {
            generation: snapshot.generation,
            sequence: snapshot.sequence,
        };
        let empty =
            snapshot.text.is_empty() && snapshot.reasoning.is_empty() && snapshot.tools.is_empty();
        if durable.covers(position) {
            self.finish_turn(w);
        } else if empty && snapshot.generation.is_none() {
            // A resync can observe the bus commit before its durable transcript row.
            if w.get(self.active)
                .is_some_and(|prior| bus_commit.covers(prior) && !durable.covers(prior))
            {
                return Ok(());
            }
            self.finish_turn(w);
        } else {
            w.set_if_changed(self.active, Some(position));
            self.text_ingress
                .edit(w, TextStreamOp::Replace(snapshot.text))?;
            self.reasoning_ingress
                .edit(w, TextStreamOp::Replace(snapshot.reasoning))?;
            w.set_if_changed(self.text_finished, false);
            w.set_if_changed(self.reasoning_finished, false);
            w.reconcile_list(self.tools, snapshot.tools.into_iter().collect());
        }
        Ok(())
    }

    fn apply(
        self,
        w: &mut WriteCx<'_>,
        envelope: LiveEnvelope,
        durable: Position,
        bus_commit: Position,
    ) -> Result<(), TextStreamError> {
        self.reconcile_turn(w, durable);
        let event = match envelope.event {
            LiveEvent::TerminalChunk { terminal, data } => {
                if w.with_row(self.terminals, &terminal, |row| row.is_some()) {
                    w.update_row(self.terminals, &terminal, |row| row.append(&data));
                } else {
                    let mut row = TerminalStreamState::default();
                    row.append(&data);
                    w.push_row(self.terminals, terminal, row);
                }
                return Ok(());
            }
            LiveEvent::ViewTouched { .. } => return Ok(()),
            LiveEvent::TurnStateChanged { ref phase } if phase != "running_llm" => return Ok(()),
            event => event,
        };
        let previous = w.get(self.active);
        let position = Position {
            sequence: envelope.sequence,
            generation: envelope.generation,
        };
        if durable.covers(position)
            || bus_commit.covers(position)
            || matches!((position.generation, previous.and_then(|prior| prior.generation)),
                (Some(incoming), Some(current)) if incoming < current)
        {
            return Ok(());
        }
        w.set(
            self.active,
            Some(Position {
                generation: position
                    .generation
                    .or_else(|| previous.and_then(|prior| prior.generation)),
                ..position
            }),
        );
        match event {
            LiveEvent::TokenDelta(delta) => {
                if !delta.is_empty() {
                    self.text_ingress.edit(w, TextStreamOp::Append(delta))?;
                    w.set_if_changed(self.text_finished, false);
                }
            }
            LiveEvent::ReasoningDelta(delta) => {
                if !delta.is_empty() {
                    self.reasoning_ingress
                        .edit(w, TextStreamOp::Append(delta))?;
                    w.set_if_changed(self.reasoning_finished, false);
                }
            }
            LiveEvent::ToolProgress { call_id, message } => {
                if let Some(changed) = w.with_row(self.tools, &call_id, |row| {
                    row.map(|previous| previous != &message)
                }) {
                    if changed {
                        w.update_row(self.tools, &call_id, |row| *row = message);
                    }
                } else {
                    w.push_row(self.tools, call_id, message);
                }
            }
            LiveEvent::TurnStateChanged { .. } => {
                self.text_ingress.edit(w, TextStreamOp::Clear)?;
                self.reasoning_ingress.edit(w, TextStreamOp::Clear)?;
                w.set_if_changed(self.text_finished, false);
                w.set_if_changed(self.reasoning_finished, false);
            }
            LiveEvent::TerminalChunk { .. } | LiveEvent::ViewTouched { .. } => unreachable!(),
        }
        Ok(())
    }

    fn reconcile_turn(self, w: &mut WriteCx<'_>, durable: Position) {
        if w.get(self.active)
            .is_some_and(|active| durable.covers(active))
        {
            self.finish_turn(w);
        }
    }

    fn finish_turn(self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.active, None);
        for buffer in [self.text_buffer, self.reasoning_buffer] {
            w.drain_text_stream(buffer);
            apply_text_op(w, buffer, TextStreamOp::Clear);
        }
        w.set_if_changed(self.text_finished, true);
        w.set_if_changed(self.reasoning_finished, true);
        w.reconcile_list(self.tools, Vec::new());
    }
}

fn apply_text_op(w: &mut WriteCx<'_>, buffer: TextBuffer, op: TextStreamOp) {
    let insert = match op {
        TextStreamOp::Append(text) => {
            w.splice_text(buffer, TextBufferEdit::Append(text));
            return;
        }
        TextStreamOp::Clear => String::new(),
        TextStreamOp::Replace(text) => text,
    };
    let len = w.with_text(buffer, str::len);
    w.splice_text(
        buffer,
        TextBufferEdit::Splice {
            range: 0..len,
            insert,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::AppRuntime;

    #[test]
    fn a_full_text_stream_applies_each_operation_once_in_order() {
        let mut app = AppRuntime::new(|_, _| unreachable!());
        let ingress = app.build(|b| TextIngress::new(b, 1)).unwrap();
        let buffer = ingress.buffer;

        app.update(None, |w| {
            ingress.edit(w, TextStreamOp::Append("α".into())).unwrap();
            assert_eq!(w.text(buffer), "");
            ingress.edit(w, TextStreamOp::Append("β".into())).unwrap();
            assert_eq!(w.text(buffer), "αβ");

            ingress.edit(w, TextStreamOp::Append("γ".into())).unwrap();
            ingress
                .edit(w, TextStreamOp::Replace("snapshot αβγ".into()))
                .unwrap();
            assert_eq!(w.text(buffer), "snapshot αβγ");

            ingress.edit(w, TextStreamOp::Append("δ".into())).unwrap();
            ingress.edit(w, TextStreamOp::Clear).unwrap();
            ingress.edit(w, TextStreamOp::Append("ε".into())).unwrap();
            assert_eq!(w.text(buffer), "");
        })
        .unwrap();
        assert_eq!(app.update(None, |w| w.text(buffer)).unwrap(), "ε");
    }

    #[test]
    fn resync_keeps_live_text_until_durable_commit_retires_pending_edits() {
        use octoii_core::stream::LiveEventBus;
        use std::num::NonZeroUsize;

        let mut app = AppRuntime::new(|_, _| unreachable!());
        let hub = app.build(|b| ThreadLiveHub::new(b, 8)).unwrap();
        let bus = LiveEventBus::new(NonZeroUsize::new(8).unwrap());
        let current = bus.for_generation(7);
        current.publish(LiveEvent::TokenDelta("live".into()));
        current.publish(LiveEvent::ReasoningDelta("reasoning".into()));
        let LiveSubscription {
            snapshot,
            mut receiver,
        } = bus.subscribe_with_snapshot();
        current.publish(LiveEvent::TokenDelta(" pending".into()));
        current.publish(LiveEvent::ReasoningDelta(" pending".into()));
        let covered = Position {
            generation: current.generation(),
            sequence: bus.watermark(),
        };
        bus.commit_turn(covered.generation, covered.sequence);
        let committed_snapshot = bus.subscribe_with_snapshot().snapshot;
        current.publish(LiveEvent::TokenDelta(" stale".into()));

        let uncommitted = Position::default();
        app.update(None, |w| {
            hub.seed(w, snapshot, uncommitted, uncommitted).unwrap();
            for _ in 0..2 {
                hub.apply(
                    w,
                    receiver.try_recv_envelope().unwrap(),
                    uncommitted,
                    uncommitted,
                )
                .unwrap();
            }
            hub.seed(w, committed_snapshot, uncommitted, covered)
                .unwrap();
            assert!(w.get(hub.active).is_some());
            assert_eq!(w.text(hub.text_buffer), "live");
            assert_eq!(w.text(hub.reasoning_buffer), "reasoning");

            hub.reconcile_turn(w, covered);
            hub.apply(
                w,
                receiver.try_recv_envelope().unwrap(),
                covered,
                uncommitted,
            )
            .unwrap();
            assert!(w.get(hub.active).is_none());
            assert!(w.get(hub.text_finished));
            assert!(w.get(hub.reasoning_finished));
            assert!(!w.drain_text_stream(hub.text_buffer));
            assert!(!w.drain_text_stream(hub.reasoning_buffer));
        })
        .unwrap();
        app.update(None, |w| {
            assert_eq!(w.text(hub.text_buffer), "");
            assert_eq!(w.text(hub.reasoning_buffer), "");
            assert!(!w.get(hub.has_live));
        })
        .unwrap();
    }
}
