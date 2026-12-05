//! Borrowed context windows. Compaction appends a recap and never edits history.
use crate::tool_contract::ThreadEvent;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, ops::Range};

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
    reverted: Vec<Range<u64>>,
    pub start: u64,
    pub carried_user: Option<u64>,
    pub recap: Option<&'a str>,
    recap_seq: Option<u64>,
    initiating_user: Option<u64>,
}
impl<'a> Window<'a> {
    pub fn new(events: &'a [(u64, ThreadEvent)], start: u64) -> Self {
        // A later restore can cover an earlier marker. Read backwards to find
        // the disjoint spans hidden by the active branch.
        let mut reverted: Vec<Range<u64>> = Vec::new();
        for (seq, event) in events.iter().rev() {
            if let ThreadEvent::CheckpointReverted { through, .. } = event
                && let Some(first) = through.checked_add(1).filter(|first| first < seq)
                && reverted.last().is_none_or(|range| !range.contains(seq))
            {
                reverted.push(first..*seq);
            }
        }
        let recap = events.iter().rev().find_map(|(seq, event)| match event {
            ThreadEvent::CompactionRecap { cut, summary }
                if cut.from == start && !is_reverted(&reverted, *seq) =>
            {
                Some((cut.kept_user, summary.as_str(), *seq))
            }
            _ => None,
        });
        Self {
            events,
            reverted,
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

    pub(crate) fn initiating_user(&self) -> Option<u64> {
        self.initiating_user
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &'a (u64, ThreadEvent)> + '_ {
        self.events.iter().filter(|(seq, event)| {
            (*seq >= self.start || Some(*seq) == self.carried_user)
                && !is_reverted(&self.reverted, *seq)
                && !matches!(
                    event,
                    ThreadEvent::CompactionRecap { .. } | ThreadEvent::CheckpointReverted { .. }
                )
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

fn is_reverted(ranges: &[Range<u64>], seq: u64) -> bool {
    let index = ranges.partition_point(|range| range.start > seq);
    ranges.get(index).is_some_and(|range| range.contains(&seq))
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
    let kept_user = if let Some(user) = window.initiating_user.filter(|seq| *seq < chosen) {
        Some(user)
    } else if matches!(first.1, ThreadEvent::UserMessage { .. }) {
        None
    } else {
        window.entries().rev().find_map(|(seq, event)| {
            (*seq < chosen && matches!(event, ThreadEvent::UserMessage { .. })).then_some(*seq)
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
        llm::{LlmResponse, ToolCall, Usage},
        tool_contract::{MessagePart, UserMessage},
    };
    use octoii_e2ee::DeviceId;
    use serde_json::json;
    fn user() -> ThreadEvent {
        UserMessage {
            parts: vec![MessagePart::Content(crate::llm::InputContent::text("task"))],
            active_view: None,
            sender_device: DeviceId([0; 32]),
        }
        .into()
    }

    #[test]
    fn reverting_again_can_restore_a_branch_and_its_compaction_recap() {
        let recap = |summary: &str| ThreadEvent::CompactionRecap {
            cut: Cut {
                kept_user: Some(1),
                from: 2,
                through: 1,
            },
            summary: summary.into(),
        };
        let events = [
            (1, user()),
            (2, user()),
            (3, recap("baseline")),
            (4, user()),
            (5, recap("later recap")),
            (
                6,
                ThreadEvent::CheckpointReverted {
                    turn_id: 4,
                    through: 3,
                },
            ),
            (7, user()),
            (
                8,
                ThreadEvent::CheckpointReverted {
                    turn_id: 6,
                    through: 5,
                },
            ),
            (9, user()),
        ];
        let first = Window::new(&events[..7], 2);
        assert_eq!(first.recap, Some("baseline"));
        assert_eq!(
            first.entries().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            [1, 2, 7]
        );
        let second = Window::new(&events, 2);
        assert_eq!(second.recap, Some("later recap"));
        assert_eq!(
            second.entries().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            [1, 2, 4, 9]
        );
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
                    duration_ms: None,
                    file_diff: None,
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
