use std::collections::BTreeMap;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Completion, LlmError, LlmMessage, LlmProvider, LlmRequest, LlmResponse, add_reasoning,
    add_text, client, sse, string, tool_call, update_usage,
};
use crate::stream::LiveEventBus;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiApi {
    Responses,
    ChatCompletions,
}

#[derive(Clone)]
pub struct OpenAiProvider {
    client: reqwest::Client,
    endpoint: Url,
    key: String,
    api: OpenAiApi,
}

impl OpenAiProvider {
    pub fn new(endpoint: Url, api_key: String, api: OpenAiApi) -> Result<Self, LlmError> {
        Ok(Self {
            client: client()?,
            endpoint,
            key: api_key,
            api,
        })
    }
}

impl LlmProvider for OpenAiProvider {
    fn complete_turn<'a>(&'a self, request: LlmRequest, live: &'a LiveEventBus) -> Completion<'a> {
        Box::pin(async move {
            let body = match self.api {
                OpenAiApi::Responses => responses_body(&request),
                OpenAiApi::ChatCompletions => chat_body(&request),
            };
            let response = self
                .client
                .post(self.endpoint.clone())
                .bearer_auth(&self.key)
                .json(&body)
                .send()
                .await?;
            let mut state = OpenAiTurn::default();
            sse::read(response, |data| {
                if data == b"[DONE]" {
                    return Ok(());
                }
                let event = serde_json::from_slice(data)?;
                match self.api {
                    OpenAiApi::Responses => state.response_event(&event, live),
                    OpenAiApi::ChatCompletions => state.chat_chunk(&event, live),
                }
            })
            .await?;
            state.finish()
        })
    }
}

fn chat_body(request: &LlmRequest) -> Value {
    let mut messages = vec![json!({"role":"system", "content":request.system_message()})];
    for message in &request.messages {
        messages.push(match message {
            LlmMessage::User(text) => json!({"role":"user", "content":text}),
            LlmMessage::Assistant { text, tool_calls } if tool_calls.is_empty() => {
                json!({"role":"assistant", "content":text})
            }
            LlmMessage::Assistant { text, tool_calls } => json!({
                "role":"assistant", "content":text,
                "tool_calls":tool_calls.iter().map(|call| json!({
                    "id":call.id, "type":"function",
                    "function":{"name":call.name,"arguments":call.arguments.to_string()}
                })).collect::<Vec<_>>(),
            }),
            LlmMessage::Tool { call_id, output } => {
                json!({"role":"tool", "tool_call_id":call_id, "content":output})
            }
        });
    }
    let mut body = json!({
        "model":request.model, "messages":messages, "stream":true, "stream_options":{"include_usage":true},
        "max_completion_tokens":request.max_output_tokens,
    });
    let tools = request.direct_tools().map(|tool| json!({
        "type":"function","function":{"name":tool.name,"description":tool.description,"parameters":tool.input_schema}
    })).collect::<Vec<_>>();
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    body
}

fn responses_body(request: &LlmRequest) -> Value {
    let mut input = Vec::new();
    for message in &request.messages {
        match message {
            LlmMessage::User(text) => input.push(json!({"role":"user","content":text})),
            LlmMessage::Assistant { text, tool_calls } => {
                if !text.is_empty() {
                    input.push(json!({"role":"assistant","content":text}));
                }
                input.extend(tool_calls.iter().map(|call| json!({
                    "type":"function_call", "call_id":call.id, "name":call.name, "arguments":call.arguments.to_string(),
                })));
            }
            LlmMessage::Tool { call_id, output } => input.push(json!({
                "type":"function_call_output", "call_id":call_id, "output":output,
            })),
        }
    }
    let mut body = json!({
        "model":request.model, "instructions":request.system_message(), "input":input, "stream":true,
        "store":false, "max_output_tokens":request.max_output_tokens,
    });
    let tools = request.direct_tools().map(|tool| json!({
        "type":"function","name":tool.name,"description":tool.description,"parameters":tool.input_schema,"strict":false,
    })).collect::<Vec<_>>();
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    body
}

#[derive(Default)]
struct OpenAiTurn {
    result: LlmResponse,
    calls: BTreeMap<u64, PartialCall>,
    completed: bool,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    json: String,
}

impl OpenAiTurn {
    fn response_event(&mut self, event: &Value, live: &LiveEventBus) -> Result<(), LlmError> {
        match string(event, "type")? {
            "response.output_text.delta" | "response.refusal.delta" => {
                add_text(&mut self.result, string(event, "delta")?, live)
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                add_reasoning(&mut self.result, string(event, "delta")?, live)
            }
            "response.completed" => {
                let response = &event["response"];
                update_usage(
                    &mut self.result.usage,
                    &response["usage"],
                    ["input_tokens", "output_tokens"],
                );
                for item in response["output"]
                    .as_array()
                    .ok_or(LlmError::Protocol("missing response output"))?
                {
                    if item["type"] == "function_call" {
                        self.result.tool_calls.push(tool_call(
                            string(item, "call_id")?,
                            string(item, "name")?,
                            serde_json::from_str(string(item, "arguments")?)?,
                        )?);
                    }
                }
                self.completed = true;
            }
            "response.incomplete" => {
                return Err(LlmError::Protocol("OpenAI Responses turn was incomplete"));
            }
            "response.failed" => return Err(provider_error(&event["response"]["error"])),
            "error" => return Err(provider_error(event)),
            _ => {}
        }
        Ok(())
    }

    fn chat_chunk(&mut self, chunk: &Value, live: &LiveEventBus) -> Result<(), LlmError> {
        if let Some(error) = chunk.get("error") {
            return Err(provider_error(error));
        }
        update_usage(
            &mut self.result.usage,
            &chunk["usage"],
            ["prompt_tokens", "completion_tokens"],
        );
        let Some(choice) = chunk["choices"].get(0) else {
            return Ok(());
        };
        let delta = &choice["delta"];
        for key in ["content", "refusal"] {
            if let Some(text) = delta[key].as_str() {
                add_text(&mut self.result, text, live);
            }
        }
        if let Some(reasoning) = delta["reasoning_content"].as_str() {
            add_reasoning(&mut self.result, reasoning, live);
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for call in calls {
                let index = call["index"]
                    .as_u64()
                    .ok_or(LlmError::Protocol("missing tool call index"))?;
                let partial = self.calls.entry(index).or_default();
                if let Some(id) = call["id"].as_str() {
                    partial.id.push_str(id);
                }
                if let Some(name) = call["function"]["name"].as_str() {
                    partial.name.push_str(name);
                }
                if let Some(json) = call["function"]["arguments"].as_str() {
                    partial.json.push_str(json);
                }
            }
        }
        match choice["finish_reason"].as_str() {
            Some("stop" | "tool_calls") => self.completed = true,
            Some(_) => return Err(LlmError::Protocol("Chat Completions turn was interrupted")),
            None => {}
        }
        Ok(())
    }

    fn finish(mut self) -> Result<LlmResponse, LlmError> {
        if !self.completed {
            return Err(LlmError::Protocol("stream ended before turn completion"));
        }
        for call in self.calls.into_values() {
            self.result.tool_calls.push(tool_call(
                &call.id,
                &call.name,
                serde_json::from_str(&call.json)?,
            )?);
        }
        Ok(self.result)
    }
}

fn provider_error(error: &Value) -> LlmError {
    LlmError::Provider(
        error["message"]
            .as_str()
            .unwrap_or("OpenAI rejected the turn")
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::LiveEvent;

    #[test]
    fn streamed_chat_joins_json_and_emits_only_text_to_live_consumers() {
        let live = LiveEventBus::new(4.try_into().unwrap());
        let mut rx = live.subscribe();
        let mut turn = OpenAiTurn::default();
        for chunk in [
            json!({"choices":[{"delta":{"content":"Calling the tool","tool_calls":[{"index":0,"id":"id","function":{"name":"read","arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":4}}),
        ] {
            turn.chat_chunk(&chunk, &live).unwrap();
        }
        let result = turn.finish().unwrap();
        assert_eq!(result.tool_calls[0].arguments, json!({"path":"a"}));
        assert_eq!(result.usage.output_tokens, 4);
        assert_eq!(
            rx.try_recv().unwrap(),
            LiveEvent::TokenDelta("Calling the tool".into())
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_truncated_responses_stream_cannot_dispatch_a_tool_call() {
        let live = LiveEventBus::new(1.try_into().unwrap());
        let mut turn = OpenAiTurn::default();
        turn.response_event(&json!({"type":"response.output_item.done","item":{"type":"function_call","name":"shell","call_id":"id","arguments":"{}"}}), &live).unwrap();
        assert!(turn.finish().is_err());
    }
}
