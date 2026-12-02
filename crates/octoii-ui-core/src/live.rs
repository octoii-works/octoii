//! Live presentation for the selected thread, shared by the transcript and its views.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use octara::{
    prelude::*,
    runtime::{ScopedState, TextStreamError, TextStreamOp, TextStreamSink},
};
use octoii_client::{Error, RuntimeHandle};
use octoii_core::stream::{
    AssistantItemId, LiveEnvelope, LiveEvent, LiveRecvError, LiveSnapshot, LiveSubscription,
    MAX_TERMINAL_ID_BYTES, RECENT_TERMINALS, TerminalTail, append_terminal_bytes,
};

use crate::App;

const RETRY_DELAY: Duration = Duration::from_millis(250);
const OFFLINE_RETRY_DELAY: Duration = Duration::from_secs(1);

async fn retry_after_disconnect(task: &TaskCx, app: App) {
    let online = task.write(|w| w.get(app.status.network_online)).flatten();
    let delay = if online == Some(false) {
        OFFLINE_RETRY_DELAY
    } else {
        RETRY_DELAY
    };
    task.sleep(delay).await;
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Position {
    generation: Option<u64>,
    sequence: u64,
}

impl Position {
    fn covers(self, position: Self) -> bool {
        match (position.generation, self.generation) {
            (Some(active), Some(done)) => active <= done,
            _ => position.sequence <= self.sequence,
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct TerminalStreamState {
    pub bytes: Arc<VecDeque<u8>>,
    pub offset: u64,
}

impl TerminalStreamState {
    fn append(&mut self, offset: u64, data: &[u8]) {
        append_terminal_bytes(
            Arc::make_mut(&mut self.bytes),
            &mut self.offset,
            offset,
            data,
        );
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
    item: Memo<Option<AssistantItemId>>,
    latest_generation: Signal<Option<u64>>,
    text_ingress: TextIngress,
    reasoning_ingress: TextIngress,
    pub text_buffer: TextBuffer,
    pub reasoning_buffer: TextBuffer,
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
        let tools = b.list();
        let active = b.signal(None::<Position>);
        Self {
            thread: b.signal(None),
            active,
            item: b.memo(move |r| r.get(active)?.generation.map(AssistantItemId)),
            latest_generation: b.signal(None),
            text_ingress,
            reasoning_ingress,
            text_buffer,
            reasoning_buffer,
            tools,
            terminals: b.list(),
            has_live: b.memo(move |r| {
                r.with_text(text_buffer, |text| !text.is_empty())
                    || r.with_text(reasoning_buffer, |text| !text.is_empty())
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
                    generation: thread.live_covered_generation(),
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
                    w.set_if_changed(hub.latest_generation, None);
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
                    retry_after_disconnect(&task, app).await;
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
                    self.seed(w, snapshot, durable)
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
                retry_after_disconnect(&task, app).await;
            }
        }
    }

    pub fn owns(self, r: &mut ReadCx<'_>, thread: &str) -> bool {
        // New views may mount before the selection watcher clears the previous buffers.
        r.with(self.thread, |owner| owner.as_deref() == Some(thread))
    }

    pub fn assistant_item(self, r: &mut ReadCx<'_>, thread: &str) -> Option<AssistantItemId> {
        if !self.owns(r, thread) {
            return None;
        }
        r.get(self.item)
    }

    fn seed(
        self,
        w: &mut WriteCx<'_>,
        snapshot: LiveSnapshot,
        durable: Position,
    ) -> Result<(), TextStreamError> {
        let mut tails: Vec<_> = snapshot.terminals.into_iter().collect();
        tails.sort_unstable_by_key(|(_, tail)| tail.last_sequence);
        w.reconcile_list(
            self.terminals,
            tails
                .into_iter()
                .map(|(id, tail)| (id, tail.into()))
                .collect(),
        );
        let position = Position {
            generation: snapshot.generation,
            sequence: snapshot.sequence,
        };
        self.reconcile_turn(w, durable);
        if self.stale_generation(w, position) {
            return Ok(());
        }
        let empty =
            snapshot.text.is_empty() && snapshot.reasoning.is_empty() && snapshot.tools.is_empty();
        if durable.covers(position) || (position.generation.is_none() && empty) {
            // A reconnect snapshot can lose the active stream. Its transcript item stays
            // held until the verified history reaches the matching reply or terminal event.
            self.finish_turn(w);
        } else {
            self.activate(w, position);
            self.text_ingress
                .edit(w, TextStreamOp::Replace(snapshot.text))?;
            self.reasoning_ingress
                .edit(w, TextStreamOp::Replace(snapshot.reasoning))?;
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
            LiveEvent::TerminalChunk {
                terminal,
                offset,
                data,
            } => {
                if terminal.len() > MAX_TERMINAL_ID_BYTES || data.is_empty() {
                    return Ok(());
                }
                if w.with_row(self.terminals, &terminal, |row| row.is_some()) {
                    w.update_row(self.terminals, &terminal, |row| row.append(offset, &data));
                    let last = w.len(self.terminals) - 1;
                    w.move_row(self.terminals, &terminal, last);
                } else {
                    let mut row = TerminalStreamState::default();
                    row.append(offset, &data);
                    if w.len(self.terminals) == RECENT_TERMINALS {
                        let oldest = w.read(|r| r.keys(self.terminals).into_iter().next());
                        if let Some(oldest) = oldest {
                            w.remove_row(self.terminals, &oldest);
                        }
                    }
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
            || self.stale_generation(w, position)
        {
            return Ok(());
        }
        let generation = position
            .generation
            .or_else(|| previous.and_then(|prior| prior.generation));
        if generation != previous.and_then(|prior| prior.generation) {
            self.finish_turn(w);
        } else if matches!(event, LiveEvent::TurnStateChanged { .. }) {
            self.clear_reply(w);
        }
        self.activate(
            w,
            Position {
                generation,
                ..position
            },
        );
        match event {
            LiveEvent::TokenDelta(delta) => {
                if !delta.is_empty() {
                    self.text_ingress.edit(w, TextStreamOp::Append(delta))?;
                }
            }
            LiveEvent::ReasoningDelta(delta) => {
                if !delta.is_empty() {
                    self.reasoning_ingress
                        .edit(w, TextStreamOp::Append(delta))?;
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
            LiveEvent::TurnStateChanged { .. } | LiveEvent::ArtifactTouched { .. } => {}
            LiveEvent::TerminalChunk { .. } | LiveEvent::ViewTouched { .. } => unreachable!(),
        }
        Ok(())
    }

    fn stale_generation(self, w: &mut WriteCx<'_>, position: Position) -> bool {
        position.generation.is_some() && position.generation < w.get(self.latest_generation)
    }

    fn activate(self, w: &mut WriteCx<'_>, position: Position) {
        let latest = w.get(self.latest_generation).max(position.generation);
        w.set_if_changed(self.latest_generation, latest);
        w.set_if_changed(self.active, Some(position));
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
        self.clear_reply(w);
        w.reconcile_list(self.tools, Vec::new());
    }

    fn clear_reply(self, w: &mut WriteCx<'_>) {
        for buffer in [self.text_buffer, self.reasoning_buffer] {
            w.drain_text_stream(buffer);
            apply_text_op(w, buffer, TextStreamOp::Clear);
        }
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
    fn reconnect_restores_the_same_terminal_eviction_order_as_the_bus() {
        use octoii_core::stream::LiveEventBus;
        use std::num::NonZeroUsize;

        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        let chunk = |n| LiveEvent::TerminalChunk {
            terminal: format!("pty-{n:02}"),
            offset: 0,
            data: vec![1],
        };
        for n in (0..RECENT_TERMINALS).rev() {
            bus.publish(chunk(n));
        }
        let LiveSubscription {
            snapshot,
            mut receiver,
        } = bus.subscribe_with_snapshot();
        bus.publish(chunk(RECENT_TERMINALS));
        let expected = bus.subscribe_with_snapshot().snapshot.terminals;
        let mut app = AppRuntime::new(|_, _| unreachable!());
        let hub = app.build(|b| ThreadLiveHub::new(b, 8)).unwrap();
        app.update(None, |w| {
            hub.seed(w, snapshot, Position::default()).unwrap();
            hub.apply(
                w,
                receiver.try_recv_envelope().unwrap(),
                Position::default(),
                Position::default(),
            )
            .unwrap();
            assert_eq!(w.len(hub.terminals), expected.len());
            for key in expected.keys() {
                assert!(w.with_row(hub.terminals, key, |row| row.is_some()));
            }
        })
        .unwrap();
    }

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
    fn an_empty_resync_restarts_ingress_and_durable_commit_rejects_late_deltas() {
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
            hub.seed(w, snapshot, uncommitted).unwrap();
            for _ in 0..2 {
                hub.apply(
                    w,
                    receiver.try_recv_envelope().unwrap(),
                    uncommitted,
                    uncommitted,
                )
                .unwrap();
            }
            hub.seed(w, committed_snapshot, uncommitted).unwrap();
            assert!(w.get(hub.active).is_none());
            assert_eq!(w.text(hub.text_buffer), "");
            assert_eq!(w.text(hub.reasoning_buffer), "");
            hub.apply(
                w,
                receiver.try_recv_envelope().unwrap(),
                covered,
                uncommitted,
            )
            .unwrap();
            assert!(w.get(hub.active).is_none());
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

    #[test]
    fn a_new_generation_remains_live_when_a_transport_sequence_restarts() {
        let mut app = AppRuntime::new(|_, _| unreachable!());
        let hub = app.build(|b| ThreadLiveHub::new(b, 8)).unwrap();
        let durable = Position {
            generation: Some(7),
            sequence: 80,
        };
        app.update(None, |w| {
            hub.seed(
                w,
                LiveSnapshot {
                    generation: Some(8),
                    sequence: 1,
                    text: "new reply".into(),
                    ..Default::default()
                },
                durable,
            )
            .unwrap();
            hub.seed(
                w,
                LiveSnapshot {
                    generation: Some(7),
                    sequence: 79,
                    text: "stale reply".into(),
                    ..Default::default()
                },
                durable,
            )
            .unwrap();
            hub.apply(
                w,
                LiveEnvelope {
                    generation: Some(7),
                    sequence: 81,
                    event: LiveEvent::TokenDelta("stale".into()),
                },
                durable,
                Position::default(),
            )
            .unwrap();
            assert_eq!(w.text(hub.text_buffer), "new reply");
            assert_eq!(w.get(hub.active).unwrap().generation, Some(8));
        })
        .unwrap();
    }
}
