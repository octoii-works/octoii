//! Product adapter over octoii-ai's vocabulary, catalogue and provider drivers.

use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use octoii_ai::{
    models::Models,
    stream::{Event, Part},
    vocabulary::{
        FunctionCall, FunctionCallOutput, Item, Message, OutputContent, ReasoningConfig, Request,
        Tool,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    declarations::{ToolDeclaration, ToolInvocation, script_tools},
    stream::{LiveEvent, LiveEventBus},
};

pub use octoii_ai::{
    catalogue::{self, Features, InputLimits, Model},
    host::{Credential, Credentials, Files, Unavailable},
    transport::{Body, Transport, TransportError},
    vocabulary::{
        Failure, FailureKind, FileRef, ImageDetail, InputContent, ReasoningEffort, Usage,
    },
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlmMessage {
    User(String),
    Content(Vec<InputContent>),
    Assistant {
        text: String,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        output: Vec<InputContent>,
        is_error: bool,
    },
}

#[derive(Clone, Debug)]
pub struct LlmRequest {
    pub model: String,
    pub reasoning: Option<ReasoningEffort>,
    pub system: String,
    pub messages: Vec<LlmMessage>,
    pub tools: Vec<ToolDeclaration>,
    pub max_output_tokens: u32,
}

fn provider_tool_name(name: String) -> String {
    if name == "secret.request" {
        "octoii_request_secret".into()
    } else {
        name
    }
}

impl LlmRequest {
    pub fn vocabulary(self) -> Request {
        let instructions = if self
            .tools
            .iter()
            .any(|tool| tool.name == "execute" && tool.invocation == ToolInvocation::Direct)
        {
            format!("{}\n\n{}", self.system, script_tools(&self.tools))
        } else {
            self.system
        };
        let mut input = Vec::new();
        for message in self.messages {
            match message {
                LlmMessage::User(text) => input.push(Item::Message(Message::User {
                    content: vec![InputContent::text(text)],
                })),
                LlmMessage::Content(content) => {
                    input.push(Item::Message(Message::User { content }))
                }
                LlmMessage::Assistant { text, tool_calls } => {
                    if !text.is_empty() {
                        input.push(Item::Message(Message::Assistant {
                            id: None,
                            content: vec![OutputContent::OutputText {
                                text,
                                annotations: Vec::new(),
                            }],
                            status: None,
                            origin: None,
                        }));
                    }
                    input.extend(tool_calls.into_iter().map(|call| {
                        Item::FunctionCall(FunctionCall {
                            id: None,
                            call_id: call.id,
                            name: provider_tool_name(call.name),
                            arguments: call.arguments.to_string(),
                            status: None,
                            origin: None,
                        })
                    }));
                }
                LlmMessage::Tool {
                    call_id,
                    output,
                    is_error,
                } => input.push(Item::FunctionCallOutput(FunctionCallOutput {
                    call_id,
                    output,
                    is_error,
                })),
            }
        }
        Request {
            model: self.model,
            instructions: Some(instructions),
            input,
            tools: self
                .tools
                .into_iter()
                .filter(|tool| {
                    matches!(
                        tool.invocation,
                        ToolInvocation::Direct | ToolInvocation::Host
                    )
                })
                .map(|tool| Tool::Function {
                    name: provider_tool_name(tool.name),
                    description: tool.description,
                    parameters: tool.input_schema,
                })
                .collect(),
            tool_choice: None,
            reasoning: self.reasoning.map(|effort| ReasoningConfig { effort }),
            format: None,
            max_output_tokens: Some(u64::from(self.max_output_tokens)),
            prompt_cache_key: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmResponse {
    pub text: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub context_tokens: Option<u64>,
    pub live_watermark: Option<u64>,
    pub generation: Option<u64>,
    /// The kernel-owned initiating event, shared by every response in the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_ms: Option<u64>,
}

impl LlmResponse {
    /// Project the durable assistant output at the same identity as its live generation.
    pub fn transcript_items(&self, source_seq: u64) -> Vec<crate::proc_kernel::TranscriptItem> {
        crate::proc_kernel::assistant_items(
            self.generation
                .unwrap_or_else(|| source_seq.saturating_sub(1)),
            source_seq,
            &self.text,
            self.reasoning.as_deref().unwrap_or_default(),
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("invalid LLM JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid LLM response: {0}")]
    Protocol(&'static str),
    #[error("LLM turn failed: {0}")]
    Provider(String),
    #[error("model context overflow")]
    ContextOverflow,
    #[error("mock provider has no scripted reply")]
    MockExhausted,
}

pub type Completion<'a> = Pin<Box<dyn Future<Output = Result<LlmResponse, LlmError>> + Send + 'a>>;

pub trait LlmProvider: Send + Sync {
    fn model(&self, _reference: &str) -> Option<Model> {
        None
    }
    fn complete_turn<'a>(&'a self, request: LlmRequest, live: &'a LiveEventBus) -> Completion<'a>;
}

/// The same driver path is used with Network or a deterministic Transport.
pub struct AiProvider {
    pub models: Arc<Models>,
    pub files: Option<Arc<dyn Files>>,
}

impl LlmProvider for AiProvider {
    fn model(&self, reference: &str) -> Option<Model> {
        self.models.model(reference)
    }

    fn complete_turn<'a>(&'a self, request: LlmRequest, live: &'a LiveEventBus) -> Completion<'a> {
        Box::pin(async move {
            let mut stream = self
                .models
                .text(&request.vocabulary(), self.files.clone())
                .await;
            while let Some(event) = stream.next().await {
                match event {
                    Event::Delta {
                        part: Part::Text | Part::Refusal,
                        text,
                        ..
                    } => live.publish(LiveEvent::TokenDelta(text)),
                    Event::Delta {
                        part: Part::Reasoning | Part::Summary,
                        text,
                        ..
                    } => live.publish(LiveEvent::ReasoningDelta(text)),
                    Event::Finished(response) => {
                        if let Some(failure) = response.failure {
                            return Err(if failure.kind == FailureKind::ContextOverflow {
                                LlmError::ContextOverflow
                            } else {
                                LlmError::Provider(failure.message)
                            });
                        }
                        let mut result = LlmResponse {
                            text: response.words(),
                            usage: response.usage.unwrap_or_default(),
                            context_tokens: response.context_tokens,
                            live_watermark: Some(live.watermark()),
                            generation: live.generation(),
                            ..Default::default()
                        };
                        for item in response.output {
                            match item {
                                Item::FunctionCall(call) => result.tool_calls.push(ToolCall {
                                    id: call.call_id,
                                    name: if call.name == "octoii_request_secret" {
                                        "secret.request".into()
                                    } else {
                                        call.name
                                    },
                                    arguments: serde_json::from_str(&call.arguments)?,
                                }),
                                Item::Reasoning(reasoning) => {
                                    result.reasoning.get_or_insert_with(String::new).push_str(
                                        &reasoning
                                            .summary
                                            .into_iter()
                                            .chain(reasoning.content)
                                            .collect::<String>(),
                                    )
                                }
                                _ => {}
                            }
                        }
                        return Ok(result);
                    }
                    _ => {}
                }
            }
            Err(LlmError::Protocol("stream ended without a response"))
        })
    }
}

#[derive(Default)]
pub struct CredentialStore(Mutex<BTreeMap<String, Credential>>);

impl Credentials for CredentialStore {
    fn read(&self, provider: &str) -> Result<Option<Credential>, Unavailable> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Unavailable("credential lock poisoned".into()))?
            .get(provider)
            .cloned())
    }
    fn keep(&self, provider: &str, credential: &Credential) -> Result<(), Unavailable> {
        self.0
            .lock()
            .map_err(|_| Unavailable("credential lock poisoned".into()))?
            .insert(provider.into(), credential.clone());
        Ok(())
    }
    fn forget(&self, provider: &str) -> Result<(), Unavailable> {
        self.0
            .lock()
            .map_err(|_| Unavailable("credential lock poisoned".into()))?
            .remove(provider);
        Ok(())
    }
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
            let mut reply = self
                .replies
                .lock()
                .map_err(|_| LlmError::Protocol("mock queue poisoned"))?
                .pop_front()
                .ok_or(LlmError::MockExhausted)??;
            if let Some(reasoning) = &reply.reasoning {
                live.publish(LiveEvent::ReasoningDelta(reasoning.clone()));
            }
            if !reply.text.is_empty() {
                live.publish(LiveEvent::TokenDelta(reply.text.clone()));
            }
            reply.live_watermark = Some(live.watermark());
            reply.generation = live.generation();
            Ok(reply)
        })
    }
}

/// Transport fixtures contain raw provider bytes; parsing stays in octoii-ai.
#[derive(Default)]
pub struct MockTransport {
    pub requests: Arc<Mutex<Vec<http::Request<bytes::Bytes>>>>,
    pub responses: Mutex<VecDeque<Vec<bytes::Bytes>>>,
}

impl Transport for MockTransport {
    fn send(
        &self,
        request: http::Request<bytes::Bytes>,
    ) -> futures_util::future::BoxFuture<'static, Result<http::Response<Body>, TransportError>>
    {
        let result = (|| {
            self.requests
                .lock()
                .map_err(|_| TransportError("request lock poisoned".into()))?
                .push(request);
            let chunks = self
                .responses
                .lock()
                .map_err(|_| TransportError("response lock poisoned".into()))?
                .pop_front()
                .ok_or_else(|| TransportError("fixture exhausted".into()))?;
            let body: Body = Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok)));
            http::Response::builder()
                .header("content-type", "text/event-stream")
                .body(body)
                .map_err(|e| TransportError(e.to_string()))
        })();
        Box::pin(async move { result })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_ai::{
        drivers,
        models::{Host, Provider},
    };
    use serde_json::json;
    use std::num::NonZeroUsize;

    #[tokio::test]
    async fn multimodal_vocabulary_catalogue_and_streaming_transport() {
        let transport = Arc::new(MockTransport::default());
        transport.responses.lock().unwrap().push_back(vec![bytes::Bytes::from_static(b"data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"content\":[]}}\n\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Hello\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello\"}]}],\"usage\":{\"input_tokens\":20,\"output_tokens\":5}}}\n\n")]);
        let credentials = Arc::new(CredentialStore::default());
        credentials
            .keep(
                "openai",
                &Credential::ApiKey {
                    api_key: "fixture".into(),
                },
            )
            .unwrap();
        let models = Arc::new(Models::new(
            Host {
                credentials,
                transport: transport.clone(),
                new_id: Arc::new(|| "id".into()),
                clock: Arc::new(|| 0),
            },
            vec![Provider::of(Arc::new(drivers::OPENAI))],
            catalogue::bundled(),
        ));
        let model = models
            .models()
            .into_iter()
            .find(|m| m.reads_images && m.reads_files)
            .unwrap();
        assert!(model.context_length.is_some());
        let provider = AiProvider {
            models,
            files: Some(Arc::new(TestFiles)),
        };
        let live = LiveEventBus::new(NonZeroUsize::new(16).unwrap());
        let mut receiver = live.subscribe();
        let file = FileRef {
            reference: "sha256:fixture".into(),
            media_type: "image/png".into(),
            filename: None,
        };
        let request = LlmRequest {
            model: model.reference(),
            reasoning: None,
            system: "System".into(),
            messages: vec![LlmMessage::Content(vec![
                InputContent::text("Inspect"),
                InputContent::InputImage {
                    file,
                    detail: ImageDetail::Low,
                },
            ])],
            tools: vec![],
            max_output_tokens: 128,
        };
        let result = provider.complete_turn(request, &live).await.unwrap();
        assert_eq!(result.text, "Hello");
        assert_eq!(result.usage.input_tokens, 20);
        assert_eq!(
            receiver.try_recv().unwrap(),
            LiveEvent::TokenDelta("Hello".into())
        );
        let requests = transport.requests.lock().unwrap();
        let body: Value = serde_json::from_slice(requests[0].body()).unwrap();
        assert_eq!(body["input"][0]["content"][0]["text"], json!("Inspect"));
        assert!(body.to_string().contains("data:image/png;base64,"));
    }

    struct TestFiles;
    impl Files for TestFiles {
        fn read(&self, _: &str) -> Result<bytes::Bytes, octoii_ai::host::NoSuchFile> {
            Ok(bytes::Bytes::from_static(b"png"))
        }
    }
}
