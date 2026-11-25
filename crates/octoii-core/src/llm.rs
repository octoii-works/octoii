mod anthropic;
mod openai;
mod sse;

use std::{collections::VecDeque, future::Future, pin::Pin, sync::Mutex, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    declarations::{Exposure, ToolDeclaration, script_tools},
    stream::{LiveEvent, LiveEventBus},
};

pub use anthropic::AnthropicProvider;
pub use openai::{OpenAiApi, OpenAiProvider};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlmMessage {
    User(String),
    Assistant {
        text: String,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        output: String,
    },
}

#[derive(Clone, Debug)]
pub struct LlmRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<LlmMessage>,
    pub tools: Vec<ToolDeclaration>,
    pub max_output_tokens: u32,
}

impl LlmRequest {
    fn system_message(&self) -> String {
        if self
            .tools
            .iter()
            .any(|tool| tool.name == "execute" && tool.exposure != Exposure::Script)
        {
            format!("{}\n\n{}", self.system, script_tools(&self.tools))
        } else {
            self.system.clone()
        }
    }

    fn direct_tools(&self) -> impl Iterator<Item = &ToolDeclaration> {
        self.tools
            .iter()
            .filter(|tool| tool.exposure != Exposure::Script)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmResponse {
    pub text: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("LLM HTTP request failed")]
    Http(#[source] reqwest::Error),
    #[error("invalid LLM JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid LLM response: {0}")]
    Protocol(&'static str),
    #[error("LLM turn failed: {0}")]
    Provider(String),
    #[error("mock provider has no scripted reply")]
    MockExhausted,
}

impl From<reqwest::Error> for LlmError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

pub type Completion<'a> = Pin<Box<dyn Future<Output = Result<LlmResponse, LlmError>> + Send + 'a>>;

pub trait LlmProvider: Send + Sync {
    fn complete_turn<'a>(
        &'a self,
        request: LlmRequest,
        live_sink: &'a LiveEventBus,
    ) -> Completion<'a>;
}

pub struct MockLlmProvider {
    replies: Mutex<VecDeque<Result<LlmResponse, LlmError>>>,
}

impl MockLlmProvider {
    pub fn new(replies: impl IntoIterator<Item = Result<LlmResponse, LlmError>>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
        }
    }
}

impl LlmProvider for MockLlmProvider {
    fn complete_turn<'a>(&'a self, _request: LlmRequest, live: &'a LiveEventBus) -> Completion<'a> {
        Box::pin(async move {
            let reply = self
                .replies
                .lock()
                .map_err(|_| LlmError::Protocol("mock response queue is poisoned"))?
                .pop_front()
                .ok_or(LlmError::MockExhausted)??;
            if let Some(reasoning) = &reply.reasoning {
                live.publish(LiveEvent::ReasoningDelta(reasoning.clone()));
            }
            if !reply.text.is_empty() {
                live.publish(LiveEvent::TokenDelta(reply.text.clone()));
            }
            Ok(reply)
        })
    }
}

fn client() -> Result<reqwest::Client, LlmError> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(120))
        .build()?)
}

fn string<'a>(value: &'a Value, field: &'static str) -> Result<&'a str, LlmError> {
    value[field].as_str().ok_or(LlmError::Protocol(field))
}

fn add_text(response: &mut LlmResponse, delta: &str, live: &LiveEventBus) {
    response.text.push_str(delta);
    live.publish(LiveEvent::TokenDelta(delta.to_owned()));
}

fn add_reasoning(response: &mut LlmResponse, delta: &str, live: &LiveEventBus) {
    response
        .reasoning
        .get_or_insert_with(String::new)
        .push_str(delta);
    live.publish(LiveEvent::ReasoningDelta(delta.to_owned()));
}

fn update_usage(usage: &mut Usage, value: &Value, keys: [&str; 2]) {
    if let Some(input) = value[keys[0]].as_u64() {
        usage.input_tokens = input;
    }
    if let Some(output) = value[keys[1]].as_u64() {
        usage.output_tokens = output;
    }
}

fn tool_call(id: &str, name: &str, arguments: Value) -> Result<ToolCall, LlmError> {
    if id.is_empty() || name.is_empty() || !arguments.is_object() {
        return Err(LlmError::Protocol("invalid tool call"));
    }
    Ok(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    })
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use serde_json::json;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        task::JoinHandle,
    };

    use super::*;
    use crate::declarations::ToolSource;

    async fn provider_fixture(events: &[Value]) -> (reqwest::Url, JoinHandle<(String, Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/completion", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let body = events
            .iter()
            .map(|event| format!("data: {event}\r\n\r\n"))
            .collect::<String>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let boundary = loop {
                let mut chunk = [0; 1024];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n != 0);
                request.extend_from_slice(&chunk[..n]);
                if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8(request[..boundary].to_vec()).unwrap();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("Content-Length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            let received = request.len() - boundary;
            request.resize(boundary + length, 0);
            if received < length {
                socket
                    .read_exact(&mut request[boundary + received..])
                    .await
                    .unwrap();
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            (
                headers,
                serde_json::from_slice(&request[boundary..]).unwrap(),
            )
        });
        (url, server)
    }

    fn request() -> LlmRequest {
        LlmRequest {
            model: "fixture-model".into(),
            system: "System instruction".into(),
            messages: vec![LlmMessage::User("Read the fixture".into())],
            tools: vec![ToolDeclaration {
                name: "read".into(),
                description: "Read a file".into(),
                input_schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
                exposure: Exposure::Both,
                source: ToolSource::Native,
            }],
            max_output_tokens: 128,
        }
    }

    #[tokio::test]
    async fn openai_responses_streams_text_and_returns_completed_calls() {
        let (url, server) = provider_fixture(&[
            json!({"type":"response.output_text.delta","delta":"Inspecting"}),
            json!({"type":"response.completed","response":{
                "output":[{"type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.txt\"}"}],
                "usage":{"input_tokens":20,"output_tokens":5}
            }}),
        ]).await;
        let provider =
            OpenAiProvider::new(url, "fixture-key".into(), OpenAiApi::Responses).unwrap();
        let live = LiveEventBus::new(NonZeroUsize::MIN);
        let mut receiver = live.subscribe();
        let result = provider.complete_turn(request(), &live).await.unwrap();
        assert_eq!(
            receiver.try_recv().unwrap(),
            LiveEvent::TokenDelta("Inspecting".into())
        );
        assert_eq!(result.text, "Inspecting");
        assert_eq!(result.tool_calls[0].arguments, json!({"path":"a.txt"}));
        assert_eq!(
            result.usage,
            Usage {
                input_tokens: 20,
                output_tokens: 5
            }
        );
        let (headers, body) = server.await.unwrap();
        assert!(headers.contains("authorization: Bearer fixture-key"));
        assert_eq!(body["store"], false);
        assert_eq!(body["tools"][0]["name"], "read");
    }

    #[tokio::test]
    async fn anthropic_streams_text_with_a_message_request() {
        let (url, server) = provider_fixture(&[
            json!({"type":"message_start","message":{"usage":{"input_tokens":22}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Here"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ]).await;
        let provider = AnthropicProvider::new(url, "fixture-key".into()).unwrap();
        let live = LiveEventBus::new(NonZeroUsize::MIN);
        let mut receiver = live.subscribe();
        let result = provider.complete_turn(request(), &live).await.unwrap();
        assert_eq!(
            receiver.try_recv().unwrap(),
            LiveEvent::TokenDelta("Here".into())
        );
        assert_eq!(result.text, "Here");
        assert_eq!(
            result.usage,
            Usage {
                input_tokens: 22,
                output_tokens: 1
            }
        );
        let (headers, body) = server.await.unwrap();
        assert!(headers.contains("x-api-key: fixture-key"));
        assert_eq!(
            body["messages"][0]["content"][0]["text"],
            "Read the fixture"
        );
        assert_eq!(body["max_tokens"], 128);
    }
}
