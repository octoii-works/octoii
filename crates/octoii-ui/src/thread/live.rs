//! Live presentation for the selected thread, shared by the transcript and its views.

use std::{cell::Cell, collections::VecDeque, rc::Rc, sync::Arc, time::Duration};

use octara::{
    prelude::*,
    runtime::{TextStreamError, TextStreamSink},
};
use octoii_core::stream::{
    LiveEnvelope, LiveEvent, LiveRecvError, LiveSnapshot, LiveSubscription, TERMINAL_BUFFER_LIMIT,
    TerminalTail,
};
use octoii_runtime::{Error, RuntimeHandle};

use crate::App;

const TEXT_FRAME: Duration = Duration::from_millis(17);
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
pub(crate) struct TerminalStreamState {
    pub(crate) bytes: Arc<VecDeque<u8>>,
    pub(crate) offset: u64,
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
pub(crate) struct ThreadLiveHub {
    pub(super) text_buffer: TextBuffer,
    pub(super) reasoning_buffer: TextBuffer,
    pub(super) text_finished: Signal<bool>,
    pub(super) reasoning_finished: Signal<bool>,
    has_text: Signal<bool>,
    pub(super) has_reasoning: Signal<bool>,
    pub(super) tools: StateList<String, String>,
    pub(crate) terminals: StateList<String, TerminalStreamState>,
    pub(super) has_live: Memo<bool>,
}

struct TextIngress {
    buffer: TextBuffer,
    sink: TextStreamSink,
    expected: Rc<Cell<usize>>,
}

impl TextIngress {
    fn new(b: &mut BuildCx<'_>, buffer: TextBuffer, finished: Signal<bool>) -> Self {
        let expected = Rc::new(Cell::new(0));
        let pending = Rc::clone(&expected);
        // Hide the old message at durable commit. Clear its backing buffer only
        // once Octara has drained the last queued append for that message.
        b.watch(
            move |r| r.get(finished).then(|| r.with_text(buffer, str::len)),
            move |w, length, _| {
                if *length == Some(pending.get()) && pending.get() != 0 {
                    replace_buffer(w, buffer, String::new());
                    pending.set(0);
                }
            },
        );
        Self {
            buffer,
            sink: b.text_stream(buffer, 256),
            expected,
        }
    }

    fn is_drained(&self, w: &mut WriteCx<'_>) -> bool {
        w.with_text(self.buffer, str::len) == self.expected.get()
    }

    fn replace(&self, w: &mut WriteCx<'_>, text: String) {
        self.expected.set(text.len());
        replace_buffer(w, self.buffer, text);
    }

    fn send(&mut self, text: String) -> Result<(), TextStreamError> {
        let len = text.len();
        self.sink.try_send(text)?;
        self.expected.set(self.expected.get() + len);
        Ok(())
    }

    fn append(&self, w: &mut WriteCx<'_>, text: &str) {
        w.append_text(self.buffer, text);
        self.expected.set(self.expected.get() + text.len());
    }
}

struct LiveIngress {
    text: TextIngress,
    reasoning: TextIngress,
}

#[derive(Clone, Copy)]
enum TextChannel {
    Text,
    Reasoning,
}

impl LiveIngress {
    fn stream(&mut self, channel: TextChannel) -> &mut TextIngress {
        match channel {
            TextChannel::Text => &mut self.text,
            TextChannel::Reasoning => &mut self.reasoning,
        }
    }

    async fn drain(&self, task: &TaskCx) -> bool {
        loop {
            match task.write(|w| self.text.is_drained(w) && self.reasoning.is_drained(w)) {
                Some(true) => return true,
                Some(false) => task.sleep(TEXT_FRAME).await,
                None => return false,
            }
        }
    }
}

impl ThreadLiveHub {
    pub(crate) fn bind(
        b: &mut BuildCx<'_>,
        app: App,
        runtime: RuntimeHandle,
        thread: String,
    ) -> Self {
        let text_finished = b.signal(true);
        let reasoning_finished = b.signal(true);
        let has_text = b.signal(false);
        let has_reasoning = b.signal(false);
        let tools = b.list();
        let hub = Self {
            text_buffer: b.text_buffer(String::new()),
            reasoning_buffer: b.text_buffer(String::new()),
            text_finished,
            reasoning_finished,
            has_text,
            has_reasoning,
            tools,
            terminals: b.list(),
            has_live: b.memo(move |r| {
                (r.get(has_text) && !r.get(text_finished))
                    || (r.get(has_reasoning) && !r.get(reasoning_finished))
                    || r.len(tools) != 0
            }),
        };

        let mut ingress = LiveIngress {
            text: TextIngress::new(b, hub.text_buffer, text_finished),
            reasoning: TextIngress::new(b, hub.reasoning_buffer, reasoning_finished),
        };
        let projection = app.data.threads.read_only().row(thread.clone());
        let committed = b.memo(move |r| {
            projection.with(r, |thread| {
                thread.map_or(Position::default(), |thread| Position {
                    generation: thread.committed_generation,
                    sequence: thread.committed_watermark,
                })
            })
        });
        let active = Rc::new(Cell::new(None));
        let visible = Rc::clone(&active);
        b.watch(
            move |r| r.get(committed),
            move |w, committed, _| hub.reconcile_turn(w, &visible, *committed),
        );
        b.spawn("Thread live stream", move |task| async move {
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
                if !ingress.drain(&task).await { return; }
                if task
                    .write(|w| {
                        let durable = w.get(committed);
                        hub.seed(w, &active, snapshot, durable, bus_commit, &ingress);
                    })
                    .is_none()
                {
                    return;
                }
                let stopped = loop {
                    let envelope = match receiver.recv_envelope().await {
                        Ok(envelope) if envelope.sequence > sequence => envelope,
                        Ok(_) => continue,
                        Err(error) => break error,
                    };
                    sequence = envelope.sequence;
                    // A splice at a generation boundary must follow all
                    // preceding appends, including appends still in the sink.
                    if matches!(&envelope.event, LiveEvent::TurnStateChanged { phase } if phase == "running_llm")
                        && !ingress.drain(&task).await
                    {
                        return;
                    }
                    let Some(delivery) = task.write(|w| {
                        let durable = w.get(committed);
                        hub.apply(w, &active, envelope, durable, bus_commit, &mut ingress)
                    }) else { return };
                    match delivery {
                        Ok(()) => {}
                        Err((_, TextStreamError::Closed(_))) => return,
                        Err((channel, TextStreamError::Full(text))) => {
                            if !ingress.drain(&task).await {
                                return;
                            }
                            if task.write(|w| {
                                // A durable commit may have settled this generation
                                // while the full queue was draining.
                                if active.get().is_some() {
                                    ingress.stream(channel).append(w, &text);
                                }
                            }).is_none() {
                                return;
                            }
                        }
                    }
                };
                drop(receiver);
                if !matches!(stopped, LiveRecvError::Lagged(_)) {
                    task.sleep(RETRY_DELAY).await;
                }
            }
        });
        hub
    }

    fn seed(
        self,
        w: &mut WriteCx<'_>,
        active: &Cell<Option<Position>>,
        snapshot: LiveSnapshot,
        durable: Position,
        bus_commit: Position,
        ingress: &LiveIngress,
    ) {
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
            active.set(None);
            self.finish_turn(w);
        } else if empty && snapshot.generation.is_none() {
            // A resync can observe the bus commit before its durable transcript row.
            if active
                .get()
                .is_some_and(|prior| bus_commit.covers(prior) && !durable.covers(prior))
            {
                return;
            }
            active.set(None);
            self.finish_turn(w);
        } else {
            active.set(Some(position));
            self.replace_text(w, ingress, snapshot.text, snapshot.reasoning);
            w.set_if_changed(self.text_finished, false);
            w.set_if_changed(self.reasoning_finished, false);
            w.reconcile_list(self.tools, snapshot.tools.into_iter().collect());
        }
    }

    fn apply(
        self,
        w: &mut WriteCx<'_>,
        active: &Cell<Option<Position>>,
        envelope: LiveEnvelope,
        durable: Position,
        bus_commit: Position,
        ingress: &mut LiveIngress,
    ) -> Result<(), (TextChannel, TextStreamError)> {
        self.reconcile_turn(w, active, durable);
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
        let previous = active.get();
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
        active.set(Some(Position {
            generation: position
                .generation
                .or_else(|| previous.and_then(|prior| prior.generation)),
            ..position
        }));
        match event {
            LiveEvent::TokenDelta(delta) => {
                if !delta.is_empty() {
                    w.set_if_changed(self.has_text, true);
                    w.set_if_changed(self.text_finished, false);
                    ingress
                        .text
                        .send(delta)
                        .map_err(|error| (TextChannel::Text, error))?;
                }
            }
            LiveEvent::ReasoningDelta(delta) => {
                if !delta.is_empty() {
                    w.set_if_changed(self.has_reasoning, true);
                    w.set_if_changed(self.reasoning_finished, false);
                    ingress
                        .reasoning
                        .send(delta)
                        .map_err(|error| (TextChannel::Reasoning, error))?;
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
                self.replace_text(w, ingress, String::new(), String::new());
                w.set_if_changed(self.text_finished, false);
                w.set_if_changed(self.reasoning_finished, false);
            }
            LiveEvent::TerminalChunk { .. } | LiveEvent::ViewTouched { .. } => unreachable!(),
        }
        Ok(())
    }

    fn reconcile_turn(
        self,
        w: &mut WriteCx<'_>,
        active: &Cell<Option<Position>>,
        durable: Position,
    ) {
        if active.get().is_some_and(|active| durable.covers(active)) {
            active.set(None);
            self.finish_turn(w);
        }
    }

    fn finish_turn(self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.has_text, false);
        w.set_if_changed(self.has_reasoning, false);
        w.set_if_changed(self.text_finished, true);
        w.set_if_changed(self.reasoning_finished, true);
        w.reconcile_list(self.tools, Vec::new());
    }

    fn replace_text(
        self,
        w: &mut WriteCx<'_>,
        ingress: &LiveIngress,
        text: String,
        reasoning: String,
    ) {
        w.set_if_changed(self.has_text, !text.is_empty());
        w.set_if_changed(self.has_reasoning, !reasoning.is_empty());
        ingress.text.replace(w, text);
        ingress.reasoning.replace(w, reasoning);
    }
}

fn replace_buffer(w: &mut WriteCx<'_>, buffer: TextBuffer, insert: String) {
    let len = w.with_text(buffer, str::len);
    w.splice_text(
        buffer,
        TextBufferEdit::Splice {
            range: 0..len,
            insert,
        },
    );
}
