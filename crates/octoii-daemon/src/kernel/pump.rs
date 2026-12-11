//! Always-on headless per-PTY output pump:
//! - Runs the 4-bucket RFC-0000/0001 filter and secret/token redactor even with 0 clients attached
//! - Locally answers Bucket A queries (`DA1/DA2/DSR/DECRQM/XTVERSION/OSC 10/11`) with zero duplicates
//! - Projects `OSC 7501/7577/7901/133` into `EventBus` & `ProcView.activity`
//! - Triggers background queue draining on Alt-Screen exit / `Idle` / `OSC 133`
//! - Fans out clean, redacted, adaptively batched `TerminalStreamEvent`s to all attached viewers.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use octoii_core::{
    BlockedKind, ExitReason, KernelEventKind, ProcActivity, ProcInstance, SessionId,
};
use octoii_osc::filter::StreamEvent;
use octoii_osc::open_osc::{Osc133Kind, Osc7501Kind, Osc7501Payload, Osc7501State};
use octoii_osc::osc7901::Osc7901Op;
use octoii_protocol::TerminalStreamEvent;
use octoii_term::{
    AttachFrame, EngineEvent, TermHandle, TermState, TerminalAttachment as PtyAttachment, ViewerId,
};
use tokio::sync::broadcast;

use crate::runtime::PtyPipeline;

use super::Microkernel;

impl Microkernel {
    pub(super) fn spawn_pty_pump(
        &self,
        instance: ProcInstance,
        session_id: SessionId,
        handle: TermHandle,
        mut pump_stream: PtyAttachment,
        pipeline: Arc<StdMutex<PtyPipeline>>,
        stream_tx: broadcast::Sender<TerminalStreamEvent>,
    ) {
        let kernel = self.clone();
        let pump_gen = pump_stream.attachment_gen;
        tokio::spawn(async move {
            let mut lifecycle_rx = handle.subscribe_events();
            let mut exited_info: Option<Option<i32>> = match handle.info().state {
                TermState::Exited(exit) => Some(exit.code),
                _ => None,
            };

            let process_bytes = |raw: &[u8], now_ms: u64| -> (Vec<u8>, bool) {
                let mut should_drain_queue = false;
                let Ok(mut guard) = pipeline.lock() else {
                    return (Vec::new(), false);
                };
                let was_alt = guard.in_alt_screen();
                let (processed, encoded) = guard.feed(raw, now_ms);
                let now_alt = guard.in_alt_screen();
                drop(guard);

                if was_alt && !now_alt {
                    should_drain_queue = true;
                }
                if let Some(frame) = encoded {
                    let _ = stream_tx.send(TerminalStreamEvent::Output(frame));
                }
                for ev in &processed.events {
                    let _ = stream_tx.send(TerminalStreamEvent::OscEvent(ev.clone()));
                    match ev {
                        StreamEvent::Osc7501(st) => {
                            let activity = map_osc7501_activity(st);
                            if matches!(st.state, Osc7501State::Idle | Osc7501State::Clear) {
                                should_drain_queue = true;
                            }
                            kernel.update_proc_activity(instance, session_id, activity);
                        }
                        StreamEvent::Osc133(sh) => {
                            if matches!(
                                sh.kind,
                                Osc133Kind::PromptStart | Osc133Kind::CommandFinished
                            ) {
                                should_drain_queue = true;
                                kernel.update_proc_activity(
                                    instance,
                                    session_id,
                                    ProcActivity::Idle,
                                );
                            }
                        }
                        StreamEvent::Osc7577(anchor) => {
                            let tool = anchor
                                .fields
                                .get("tool")
                                .or(anchor.cmd.as_ref())
                                .or_else(|| anchor.fields.get("app"))
                                .cloned()
                                .unwrap_or_default();
                            let resume_id = anchor
                                .id
                                .as_ref()
                                .or_else(|| anchor.fields.get("resume_id"))
                                .cloned()
                                .unwrap_or_default();
                            if !tool.is_empty() || !resume_id.is_empty() {
                                kernel.runtime.events().publish(
                                    now_ms,
                                    kernel.node.root_actor(),
                                    Some(session_id),
                                    KernelEventKind::ProcResumeUpdated {
                                        instance,
                                        session_id,
                                        tool,
                                        resume_id,
                                    },
                                );
                            }
                        }
                        _ => {}
                    }
                }
                for (msg, _outcome) in &processed.signed_messages {
                    let op = match msg.op {
                        Osc7901Op::Upsert => "upsert".to_string(),
                        Osc7901Op::Delete => "delete".to_string(),
                    };
                    kernel.runtime.events().publish(
                        now_ms,
                        kernel.node.root_actor(),
                        Some(session_id),
                        KernelEventKind::Osc7901Message {
                            instance,
                            session_id,
                            message_id: msg.id.clone(),
                            op,
                            to: msg.to.clone(),
                            body: msg.body.clone(),
                            body_ref: msg.body_ref.clone(),
                        },
                    );
                }
                (processed.local_replies, should_drain_queue)
            };

            loop {
                if let Some(code) = exited_info {
                    while let Ok(Some(AttachFrame::Data { bytes, .. })) = tokio::time::timeout(
                        Duration::from_millis(20),
                        pump_stream.next_frame(),
                    )
                    .await
                    {
                        let _ = process_bytes(&bytes, kernel.clock.now_ms());
                    }
                    if let Ok(mut guard) = pipeline.lock()
                        && let Some(frame) = guard.flush_now(kernel.clock.now_ms())
                    {
                        let _ = stream_tx.send(TerminalStreamEvent::Output(frame));
                    }
                    let reason = code.map(ExitReason::Code).unwrap_or(ExitReason::Lost);
                    let _ = stream_tx.send(TerminalStreamEvent::Exited { code, reason });
                    let _ = handle.detach(ViewerId(0), pump_gen).await;
                    kernel.record_proc_exit(instance, code, reason);
                    break;
                }

                let now_ms = kernel.clock.now_ms();
                let pending_deadline = pipeline.lock().ok().and_then(|g| g.next_deadline_ms());
                enum PumpTick {
                    Frame(Option<AttachFrame>),
                    Flush(u64),
                    Exited(Option<i32>),
                    Ignore,
                }
                let tick = if let Some(deadline) = pending_deadline {
                    let wait_ms = deadline.saturating_sub(now_ms).clamp(1, 50);
                    tokio::select! {
                        biased;
                        frame = pump_stream.next_frame() => PumpTick::Frame(frame),
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => PumpTick::Flush(deadline),
                        ev = lifecycle_rx.recv() => match ev {
                            Ok(EngineEvent::Lifecycle(TermState::Exited(exit))) => PumpTick::Exited(exit.code),
                            _ => PumpTick::Ignore,
                        },
                    }
                } else {
                    tokio::select! {
                        biased;
                        frame = pump_stream.next_frame() => PumpTick::Frame(frame),
                        ev = lifecycle_rx.recv() => match ev {
                            Ok(EngineEvent::Lifecycle(TermState::Exited(exit))) => PumpTick::Exited(exit.code),
                            _ => PumpTick::Ignore,
                        },
                    }
                };

                match tick {
                    PumpTick::Ignore => continue,
                    PumpTick::Exited(code) => {
                        exited_info = Some(code);
                    }
                    PumpTick::Flush(deadline) => {
                        let flush_now_ms = kernel.clock.now_ms().max(deadline);
                        if let Ok(mut guard) = pipeline.lock()
                            && let Some(frame) = guard.poll_flush(flush_now_ms)
                        {
                            let _ = stream_tx.send(TerminalStreamEvent::Output(frame));
                        }
                    }
                    PumpTick::Frame(None) => {
                        let code = match handle.info().state {
                            TermState::Exited(exit) => exit.code,
                            _ => None,
                        };
                        exited_info = Some(code);
                    }
                    PumpTick::Frame(Some(AttachFrame::Data { bytes, .. })) => {
                        let (local_replies, should_drain) =
                            process_bytes(&bytes, kernel.clock.now_ms());
                        if !local_replies.is_empty() {
                            let _ = handle.write_query_response(local_replies).await;
                        }
                        if should_drain {
                            let k = kernel.clone();
                            tokio::spawn(async move {
                                k.drain_queue_for_proc(session_id, instance).await;
                            });
                        }
                    }
                    PumpTick::Frame(Some(AttachFrame::ResyncRequired)) => {
                        if let Ok(mut guard) = pipeline.lock()
                            && let Some(frame) = guard.flush_now(kernel.clock.now_ms())
                        {
                            let _ = stream_tx.send(TerminalStreamEvent::Output(frame));
                        }
                    }
                }
            }
        });
    }

    pub(super) fn update_proc_activity(
        &self,
        instance: ProcInstance,
        session_id: SessionId,
        activity: ProcActivity,
    ) {
        let now = self.clock.now_ms();
        let changed = {
            let Ok(mut guard) = self.store.lock() else {
                return;
            };
            let Some(live) = guard.procs.get_mut(&instance) else {
                return;
            };
            if live.view.activity == activity {
                false
            } else {
                live.view.activity = activity.clone();
                true
            }
        };
        if changed {
            self.runtime.events().publish(
                now,
                self.node.root_actor(),
                Some(session_id),
                KernelEventKind::ProcActivity {
                    instance,
                    session_id,
                    activity,
                },
            );
        }
    }

    /// Processes a raw PTY chunk through the per-proc 4-bucket OSC filter and adaptive batcher.
    pub fn process_stream_chunk(
        &self,
        target: ProcInstance,
        raw: &[u8],
    ) -> Vec<TerminalStreamEvent> {
        let now_ms = self.clock.now_ms();
        let mut out = Vec::new();
        if let Some((processed, encoded)) =
            self.runtime.feed_pty_output(target.proc_id, raw, now_ms)
        {
            if let Some(frame) = encoded {
                out.push(TerminalStreamEvent::Output(frame));
            }
            for ev in processed.events {
                out.push(TerminalStreamEvent::OscEvent(ev));
            }
        } else if !raw.is_empty() {
            out.push(TerminalStreamEvent::Output(
                octoii_stream::codec::encode_payload(raw),
            ));
        }
        out
    }
}

fn map_osc7501_activity(payload: &Osc7501Payload) -> ProcActivity {
    match payload.state {
        Osc7501State::Idle | Osc7501State::Clear => ProcActivity::Idle,
        Osc7501State::Working => ProcActivity::Working {
            progress: payload.progress,
        },
        Osc7501State::Blocked => ProcActivity::Blocked {
            kind: match payload.kind {
                Some(Osc7501Kind::Permission) => BlockedKind::Permission,
                Some(Osc7501Kind::Auth) => BlockedKind::Auth,
                Some(Osc7501Kind::Question) | None => BlockedKind::Question,
            },
            summary: payload
                .msg
                .clone()
                .or_else(|| payload.title.clone())
                .unwrap_or_default(),
        },
        Osc7501State::Done => ProcActivity::Done,
        Osc7501State::Error => ProcActivity::Error {
            summary: payload
                .msg
                .clone()
                .or_else(|| payload.title.clone())
                .unwrap_or_default(),
        },
    }
}
