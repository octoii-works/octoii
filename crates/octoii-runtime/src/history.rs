//! Convert durable thread events into the model's multimodal message history.
use std::collections::BTreeSet;

use octoii_core::{
    agent::{MessagePart, ThreadEvent},
    llm::{InputContent, LlmMessage},
    view::ViewEvidence,
};

fn result_content(value: &serde_json::Value) -> Vec<InputContent> {
    fn images(value: &serde_json::Value, output: &mut Vec<InputContent>) {
        if let Ok(content) = serde_json::from_value::<InputContent>(value.clone())
            && !matches!(content, InputContent::InputText { .. })
        {
            output.push(content);
            return;
        }
        if value["type"] == "image"
            && let (Some(blob), Some(media_type)) =
                (value["blob"].as_str(), value["media_type"].as_str())
        {
            output.push(InputContent::InputImage {
                file: octoii_core::llm::FileRef {
                    reference: format!("blob:{blob}"),
                    media_type: media_type.into(),
                    filename: None,
                },
                detail: Default::default(),
            });
        }
        if let Some(resource) = value.get("resource") {
            images(resource, output);
        }
        if let Some(blocks) = value["images"].as_array() {
            for image in blocks {
                images(image, output);
            }
        }
    }
    let mut output = Vec::new();
    images(value, &mut output);
    if output.is_empty() {
        return vec![InputContent::text(value.to_string())];
    }
    let mut metadata = value.clone();
    if let Some(object) = metadata.as_object_mut() {
        object.remove("blob");
        object.remove("images");
    }
    output.insert(0, InputContent::text(metadata.to_string()));
    output
}

pub(crate) fn history<'a>(events: impl Iterator<Item = &'a ThreadEvent>) -> Vec<LlmMessage> {
    let mut messages = Vec::new();
    let mut deferred = Vec::new();
    let mut pending = BTreeSet::new();
    for event in events {
        let message = match event {
            ThreadEvent::UserMessage {
                parts, active_view, ..
            } => {
                let mut content = Vec::new();
                for part in parts {
                    match part {
                        MessagePart::Content(part) => content.push(part.clone()),
                        MessagePart::ViewRef(reference) => {
                            if let Some(note) = &reference.note {
                                content.push(InputContent::text(format!(
                                    "Comment on view {}: {note}",
                                    reference.view_id
                                )));
                            }
                            match &reference.evidence {
                                ViewEvidence::Text { snippet } => content.push(InputContent::text(
                                    format!("View {}: {snippet}", reference.view_id),
                                )),
                                ViewEvidence::Snapshot { blob, media_type } => {
                                    content.push(InputContent::InputImage {
                                        file: octoii_core::llm::FileRef {
                                            reference: format!(
                                                "blob:{}",
                                                hex::encode(blob.encode())
                                            ),
                                            media_type: media_type.clone(),
                                            filename: None,
                                        },
                                        detail: Default::default(),
                                    })
                                }
                            }
                        }
                    }
                }
                if let Some(active) = active_view {
                    content.push(InputContent::text(format!(
                        "Active view {}",
                        serde_json::json!(active)
                    )));
                }
                LlmMessage::Content(content)
            }
            ThreadEvent::ThreadSignal(payload) => LlmMessage::Content(vec![InputContent::text(
                format!("Message from another thread:\n{payload}"),
            )]),
            ThreadEvent::WatchTriggered {
                reason, payload, ..
            } => {
                let mut input = vec![InputContent::text(format!("Watch triggered: {reason}"))];
                if let Some(payload) = payload {
                    input.push(InputContent::text(format!("Watch event data:\n{payload}")));
                }
                LlmMessage::Content(input)
            }
            ThreadEvent::AssistantTurn(reply) => LlmMessage::Assistant {
                text: reply.text.clone(),
                tool_calls: reply.tool_calls.clone(),
            },
            ThreadEvent::ToolResult {
                call_id,
                output,
                is_error,
                ..
            } => LlmMessage::Tool {
                call_id: call_id.clone(),
                output: result_content(output),
                is_error: *is_error,
            },
            _ => continue,
        };
        match &message {
            LlmMessage::Assistant { tool_calls, .. } => {
                pending.extend(tool_calls.iter().map(|call| call.id.clone()))
            }
            LlmMessage::Tool { call_id, .. } => {
                pending.remove(call_id);
            }
            LlmMessage::User(_) | LlmMessage::Content(_) if !pending.is_empty() => {
                deferred.push(message);
                continue;
            }
            _ => {}
        }
        messages.push(message);
        if pending.is_empty() {
            messages.append(&mut deferred);
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{agent::UserMessage, llm::Usage};
    use serde_json::json;
    use siphon_store::DeviceId;

    #[test]
    fn history_defers_steers_until_all_parallel_tool_results_are_paired() {
        let call = octoii_core::llm::ToolCall {
            id: "c".into(),
            name: "read".into(),
            arguments: json!({}),
        };
        let events = [
            ThreadEvent::AssistantTurn(octoii_core::llm::LlmResponse {
                tool_calls: vec![call],
                usage: Usage::default(),
                ..Default::default()
            }),
            ThreadEvent::from(UserMessage {
                parts: vec![MessagePart::Content(octoii_core::llm::InputContent::text(
                    "steer",
                ))],
                active_view: None,
                sender_device: DeviceId([0; 32]),
            }),
            ThreadEvent::ToolResult {
                call_id: "c".into(),
                tool_name: "read".into(),
                output: json!("ok"),
                is_error: false,
                interrupted: false,
                view_id: None,
            },
        ];
        let history = history(events.iter());
        assert!(matches!(history[1], LlmMessage::Tool { .. }));
        assert!(matches!(history[2], LlmMessage::Content(_)));
    }
}
