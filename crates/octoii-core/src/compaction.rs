//! Borrowed context windows. Compaction appends a recap and never edits history.
use crate::agent::ThreadEvent;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const RESERVE_TOKENS: u64 = 16 * 1024;
pub const KEPT_TOKENS: u64 = 20_000;
pub const COMPACT_EFFECT_KIND: &[u8] = b"llm.compact";
pub const CONTEXT_OVERFLOW: &[u8] = b"octoii.context_overflow";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Cut {
    pub kept_user: Option<u64>,
    pub from: u64,
    pub through: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Compaction {
    pub cut: Cut,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompactionInput {
    pub model: String,
    pub window_start: u64,
    pub retention: Retention,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retention {
    TokenBudget { initiating_user: Option<u64> },
    LatestTurn,
}

pub struct Window<'a> {
    events: &'a [(u64, ThreadEvent)],
    pub start: u64,
    pub carried_user: Option<u64>,
    pub recap: Option<&'a str>,
    recap_seq: Option<u64>,
    initiating_user: Option<u64>,
}
impl<'a> Window<'a> {
    pub fn new(events: &'a [(u64, ThreadEvent)], start: u64) -> Self {
        let recap = events.iter().rev().find_map(|(seq, event)| match event {
            ThreadEvent::CompactionRecap { cut, summary } if cut.from == start => {
                Some((cut.kept_user, summary.as_str(), *seq))
            }
            _ => None,
        });
        Self {
            events,
            start,
            carried_user: recap.and_then(|r| r.0),
            recap: recap.map(|r| r.1),
            recap_seq: recap.map(|r| r.2),
            initiating_user: None,
        }
    }
    pub fn with_initiating_user(mut self, seq: u64) -> Self {
        self.initiating_user = Some(seq);
        self
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &'a (u64, ThreadEvent)> + '_ {
        self.events.iter().filter(|(seq, event)| {
            (*seq >= self.start || Some(*seq) == self.carried_user)
                && !matches!(event, ThreadEvent::CompactionRecap { .. })
        })
    }

    pub fn compacted_entries(
        &self,
        cut: Cut,
    ) -> impl DoubleEndedIterator<Item = &'a (u64, ThreadEvent)> + '_ {
        self.entries().filter(move |(seq, _)| {
            *seq >= self.start && *seq < cut.from && Some(*seq) != cut.kept_user
        })
    }
}

fn estimate(event: &ThreadEvent) -> u64 {
    serde_json::to_vec(event).map_or(0, |bytes| (bytes.len() as u64).div_ceil(4))
}

pub fn tokens(window: &Window<'_>) -> u64 {
    let last = window.entries().rev().find_map(|(seq, event)| {
        if *seq < window.start || window.recap_seq.is_some_and(|recap| *seq <= recap) {
            return None;
        }
        match event {
            ThreadEvent::AssistantTurn(reply) if reply.usage.input_tokens > 0 => Some((
                *seq,
                reply
                    .context_tokens
                    .unwrap_or(reply.usage.input_tokens)
                    .saturating_add(reply.usage.output_tokens),
            )),
            _ => None,
        }
    });
    match last {
        Some((at, count)) => count.saturating_add(
            window
                .entries()
                .filter(|(seq, _)| *seq > at)
                .map(|(_, event)| estimate(event))
                .sum(),
        ),
        None => window
            .entries()
            .map(|(_, event)| estimate(event))
            .sum::<u64>()
            .saturating_add(window.recap.map_or(0, |s| (s.len() as u64).div_ceil(4))),
    }
}
pub fn is_full(window: &Window<'_>, context_length: Option<u64>) -> bool {
    context_length.is_some_and(|context| tokens(window).saturating_add(RESERVE_TOKENS) > context)
}

pub fn cut(window: &Window<'_>) -> Option<Cut> {
    let steps = complete_steps(window);
    let mut chosen = steps.last()?.0;
    for (step, _) in steps.into_iter().rev() {
        let size = window
            .entries()
            .filter(|(seq, _)| seq >= step)
            .map(|(_, event)| estimate(event))
            .sum::<u64>();
        if size > KEPT_TOKENS {
            break;
        }
        chosen = *step;
    }
    cut_at(window, chosen)
}

pub fn requested_cut(window: &Window<'_>) -> Option<Cut> {
    let (start, _) = complete_steps(window)
        .into_iter()
        .rev()
        .find(|(_, event)| matches!(event, ThreadEvent::UserMessage { .. }))?;
    cut_at(window, *start)
}

fn complete_steps<'a>(window: &Window<'a>) -> Vec<&'a (u64, ThreadEvent)> {
    let mut pending = BTreeSet::new();
    let mut steps = Vec::new();
    for entry @ (seq, event) in window.entries() {
        if *seq < window.start {
            continue;
        }
        if pending.is_empty()
            && matches!(
                event,
                ThreadEvent::UserMessage { .. } | ThreadEvent::AssistantTurn(_)
            )
        {
            steps.push(entry);
        }
        match event {
            ThreadEvent::AssistantTurn(reply) => {
                pending.extend(reply.tool_calls.iter().map(|call| call.id.as_str()))
            }
            ThreadEvent::ToolCall(call) => {
                pending.insert(call.id.as_str());
            }
            ThreadEvent::ToolResult { call_id, .. } => {
                pending.remove(call_id.as_str());
            }
            _ => {}
        }
    }
    steps
}

fn cut_at(window: &Window<'_>, chosen: u64) -> Option<Cut> {
    let first = window.entries().find(|(seq, _)| *seq == chosen)?;
    let kept_user = if matches!(first.1, ThreadEvent::UserMessage { .. }) {
        None
    } else {
        window
            .initiating_user
            .filter(|seq| *seq < chosen)
            .or_else(|| {
                window.entries().rev().find_map(|(seq, event)| {
                    (*seq < chosen && matches!(event, ThreadEvent::UserMessage { .. }))
                        .then_some(*seq)
                })
            })
    };
    let through = window
        .entries()
        .filter(|(seq, _)| *seq >= window.start && *seq < chosen && Some(*seq) != kept_user)
        .map(|(seq, _)| *seq)
        .next_back()?;
    Some(Cut {
        kept_user,
        from: chosen,
        through,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::{MessagePart, UserMessage},
        llm::{LlmResponse, ToolCall, Usage},
    };
    use serde_json::json;
    use siphon_store::DeviceId;
    fn user() -> ThreadEvent {
        UserMessage {
            parts: vec![MessagePart::Content(crate::llm::InputContent::text("task"))],
            active_view: None,
            sender_device: DeviceId([0; 32]),
        }
        .into()
    }
    #[test]
    fn cuts_before_complete_steps_and_preserves_initiating_input_without_copying() {
        let call = ToolCall {
            id: "c".into(),
            name: "read".into(),
            arguments: json!({}),
        };
        let mut events = vec![
            (0, user()),
            (
                1,
                ThreadEvent::AssistantTurn(LlmResponse {
                    text: "x".repeat(90_000),
                    tool_calls: vec![call.clone()],
                    ..Default::default()
                }),
            ),
            (2, ThreadEvent::ToolCall(call)),
            (
                3,
                ThreadEvent::ToolResult {
                    call_id: "c".into(),
                    tool_name: "read".into(),
                    output: json!("ok"),
                    is_error: false,
                    interrupted: false,
                    view_id: None,
                },
            ),
            (
                4,
                ThreadEvent::AssistantTurn(LlmResponse {
                    text: "latest".into(),
                    usage: Usage {
                        input_tokens: 80_000,
                        output_tokens: 2,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            ),
        ];
        let window = Window::new(&events, 0);
        assert_eq!(tokens(&window), 80_002);
        assert!(is_full(&window, Some(90_000)));
        let cut = cut(&window).unwrap();
        assert_eq!(
            cut,
            Cut {
                kept_user: Some(0),
                from: 4,
                through: 3
            }
        );
        let bytes = serde_json::to_vec(&events).unwrap();
        events.push((
            5,
            ThreadEvent::CompactionRecap {
                cut,
                summary: "recap".into(),
            },
        ));
        let next = Window::new(&events, cut.from);
        assert_eq!(next.entries().map(|(s, _)| *s).collect::<Vec<_>>(), [0, 4]);
        assert!(tokens(&next) < 1000);
        assert!(std::ptr::eq(next.entries().next().unwrap(), &events[0]));
        assert_eq!(serde_json::to_vec(&events[..5]).unwrap(), bytes);
    }
}
