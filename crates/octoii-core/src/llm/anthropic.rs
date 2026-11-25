use std::collections::BTreeMap;

use reqwest::Url;
use serde_json::{Value, json};

use super::{
    Completion, LlmError, LlmMessage, LlmProvider, LlmRequest, LlmResponse, add_reasoning,
    add_text, client, sse, string, tool_call, update_usage,
};
use crate::stream::LiveEventBus;

#[derive(Clone)]
pub struct AnthropicProvider {
    client: reqwest::Client,
    endpoint: Url,
    key: String,
}

impl AnthropicProvider {
    pub fn new(endpoint: Url, api_key: String) -> Result<Self, LlmError> {
        Ok(Self {
            client: client()?,
            endpoint,
            key: api_key,
        })
    }
}

impl LlmProvider for AnthropicProvider {
    fn complete_turn<'a>(&'a self, request: LlmRequest, live: &'a LiveEventBus) -> Completion<'a> {
        Box::pin(async move {
            let response = self
                .client
                .post(self.endpoint.clone())
                .header("anthropic-version", "2023-06-01")
                .header("x-api-key", &self.key)
                .json(&messages_body(&request))
                .send()
                .await?;
            let mut turn = AnthropicTurn::default();
            sse::read(response, |data| {
                turn.event(&serde_json::from_slice(data)?, live)
            })
            .await?;
            if !turn.completed {
                return Err(LlmError::Protocol("stream ended before message_stop"));
            }
            Ok(turn.result)
        })
    }
}

fn messages_body(request: &LlmRequest) -> Value {
    let mut messages: Vec<Message> = Vec::new();
    for message in &request.messages {
        match message {
            LlmMessage::User(text) => {
                push_block(&mut messages, "user", json!({"type":"text","text":text}))
            }
            LlmMessage::Assistant { text, tool_calls } => {
                if !text.is_empty() {
                    push_block(
                        &mut messages,
                        "assistant",
                        json!({"type":"text","text":text}),
                    );
                }
                for call in tool_calls {
                    push_block(
                        &mut messages,
                        "assistant",
                        json!({"type":"tool_use","id":call.id,"name":call.name,"input":call.arguments}),
                    );
                }
            }
            LlmMessage::Tool { call_id, output } => {
                push_block(
                    &mut messages,
                    "user",
                    json!({"type":"tool_result","tool_use_id":call_id,"content":output}),
                );
            }
        }
    }
    let messages = messages
        .into_iter()
        .map(|message| json!({"role":message.role, "content":message.blocks}))
        .collect::<Vec<_>>();
    let mut body = json!({
        "model":request.model, "system":request.system_message(), "messages":messages,
        "max_tokens":request.max_output_tokens, "stream":true,
    });
    let tools = request
        .direct_tools()
        .map(|tool| {
            json!({
                "name":tool.name,"description":tool.description,"input_schema":tool.input_schema,
            })
        })
        .collect::<Vec<_>>();
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    body
}

struct Message {
    role: &'static str,
    blocks: Vec<Value>,
}

fn push_block(messages: &mut Vec<Message>, role: &'static str, block: Value) {
    if let Some(last) = messages.last_mut().filter(|last| last.role == role) {
        last.blocks.push(block);
    } else {
        messages.push(Message {
            role,
            blocks: vec![block],
        });
    }
}

#[derive(Default)]
struct AnthropicTurn {
    result: LlmResponse,
    tools: BTreeMap<u64, PartialTool>,
    stopped: bool,
    completed: bool,
}

struct PartialTool {
    id: String,
    name: String,
    initial: Value,
    json: String,
}

impl AnthropicTurn {
    fn event(&mut self, event: &Value, live: &LiveEventBus) -> Result<(), LlmError> {
        match string(event, "type")? {
            "message_start" => update_usage(
                &mut self.result.usage,
                &event["message"]["usage"],
                ["input_tokens", "output_tokens"],
            ),
            "content_block_start" => self.start_block(event, live)?,
            "content_block_delta" => self.block_delta(event, live)?,
            "content_block_stop" => self.end_block(block_index(event)?)?,
            "message_delta" => {
                update_usage(
                    &mut self.result.usage,
                    &event["usage"],
                    ["input_tokens", "output_tokens"],
                );
                match event["delta"]["stop_reason"].as_str() {
                    Some("end_turn" | "stop_sequence" | "tool_use") => self.stopped = true,
                    Some(_) => return Err(LlmError::Protocol("Anthropic turn was interrupted")),
                    None => {}
                }
            }
            "message_stop" => {
                if !self.stopped || !self.tools.is_empty() {
                    return Err(LlmError::Protocol("incomplete Anthropic message"));
                }
                self.completed = true;
            }
            "error" => {
                return Err(LlmError::Provider(
                    event["error"]["message"]
                        .as_str()
                        .unwrap_or("Anthropic rejected the turn")
                        .to_owned(),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn start_block(&mut self, event: &Value, live: &LiveEventBus) -> Result<(), LlmError> {
        let content = &event["content_block"];
        match string(content, "type")? {
            "tool_use" => {
                let tool = PartialTool {
                    id: string(content, "id")?.into(),
                    name: string(content, "name")?.into(),
                    initial: content["input"].clone(),
                    json: String::new(),
                };
                if self.tools.insert(block_index(event)?, tool).is_some() {
                    return Err(LlmError::Protocol("duplicate Anthropic tool block"));
                }
            }
            "text" => {
                let text = string(content, "text")?;
                if !text.is_empty() {
                    add_text(&mut self.result, text, live);
                }
            }
            "thinking" => {
                let text = string(content, "thinking")?;
                if !text.is_empty() {
                    add_reasoning(&mut self.result, text, live);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn block_delta(&mut self, event: &Value, live: &LiveEventBus) -> Result<(), LlmError> {
        let delta = &event["delta"];
        match string(delta, "type")? {
            "text_delta" => add_text(&mut self.result, string(delta, "text")?, live),
            "thinking_delta" => add_reasoning(&mut self.result, string(delta, "thinking")?, live),
            "input_json_delta" => {
                let tool = self
                    .tools
                    .get_mut(&block_index(event)?)
                    .ok_or(LlmError::Protocol("tool delta has no matching block"))?;
                tool.json.push_str(string(delta, "partial_json")?);
            }
            _ => {}
        }
        Ok(())
    }

    fn end_block(&mut self, index: u64) -> Result<(), LlmError> {
        if let Some(partial) = self.tools.remove(&index) {
            let arguments = if partial.json.is_empty() {
                partial.initial
            } else {
                serde_json::from_str(&partial.json)?
            };
            self.result
                .tool_calls
                .push(tool_call(&partial.id, &partial.name, arguments)?);
        }
        Ok(())
    }
}

fn block_index(event: &Value) -> Result<u64, LlmError> {
    event["index"]
        .as_u64()
        .ok_or(LlmError::Protocol("missing content block index"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolCall;

    #[test]
    fn tool_results_share_a_single_user_message() {
        let request = LlmRequest {
            model: "test".into(),
            system: "test".into(),
            messages: vec![
                LlmMessage::User("start".into()),
                LlmMessage::Assistant {
                    text: "".into(),
                    tool_calls: vec![
                        ToolCall {
                            id: "1".into(),
                            name: "read".into(),
                            arguments: json!({"path":"x"}),
                        },
                        ToolCall {
                            id: "2".into(),
                            name: "read".into(),
                            arguments: json!({"path":"y"}),
                        },
                    ],
                },
                LlmMessage::Tool {
                    call_id: "1".into(),
                    output: "x".into(),
                },
                LlmMessage::Tool {
                    call_id: "2".into(),
                    output: "y".into(),
                },
            ],
            tools: vec![],
            max_output_tokens: 50,
        };
        let body = messages_body(&request);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "1");
    }

    #[test]
    fn tool_arguments_are_parsed_only_after_the_block_closes() {
        let mut turn = AnthropicTurn::default();
        let live = LiveEventBus::new(1.try_into().unwrap());
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"id","name":"read","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"a\"}"}}),
        ] {
            turn.event(&event, &live).unwrap();
        }
        assert!(turn.result.tool_calls.is_empty());
        for event in [
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":6}}),
            json!({"type":"message_stop"}),
        ] {
            turn.event(&event, &live).unwrap();
        }
        assert!(turn.completed);
        assert_eq!(turn.result.tool_calls[0].arguments, json!({"path":"a"}));
        assert_eq!(turn.result.usage.output_tokens, 6);
    }
}
