//! Product adapter over octoii-ai's vocabulary, catalogue and provider drivers.

use std::{
    collections::BTreeMap,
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
use zeroize::Zeroize;

use octoii_core::{
    MessageRole, TextKind,
    declarations::{ToolDeclaration, ToolInvocation, script_tools},
};
use octoii_protocol::settings::{ProviderKey, ReasoningEffort};

pub use octoii_ai::{
    catalogue::{self, Features, InputLimits, Model},
    host::{Credential, Credentials, Files, Unavailable},
    transport::{Body, Transport, TransportError},
    vocabulary::{Failure, FailureKind, FileRef, ImageDetail, InputContent, Usage},
};

pub(crate) fn provider_effort(effort: ReasoningEffort) -> octoii_ai::vocabulary::ReasoningEffort {
    use octoii_ai::vocabulary::ReasoningEffort as Provider;

    match effort {
        ReasoningEffort::None => Provider::None,
        ReasoningEffort::Minimal => Provider::Minimal,
        ReasoningEffort::Low => Provider::Low,
        ReasoningEffort::Medium => Provider::Medium,
        ReasoningEffort::High => Provider::High,
        ReasoningEffort::Xhigh => Provider::Xhigh,
        ReasoningEffort::Max => Provider::Max,
    }
}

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
    pub frozen_context: String,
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
        let mut instructions = if self
            .tools
            .iter()
            .any(|tool| tool.name == "execute" && tool.invocation == ToolInvocation::Direct)
        {
            format!("{}\n\n{}", self.system, script_tools(&self.tools))
        } else {
            self.system
        };
        if !self.frozen_context.is_empty() {
            instructions.push_str("\n\n");
            instructions.push_str(&self.frozen_context);
        }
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
            reasoning: self.reasoning.map(|effort| ReasoningConfig {
                effort: provider_effort(effort),
            }),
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
}

/// The same provider path is used with Network or a deterministic Transport.
pub struct ModelProvider {
    pub models: Arc<Models>,
    pub files: Option<Arc<dyn Files>>,
}

impl ModelProvider {
    pub async fn complete_turn(
        &self,
        request: LlmRequest,
        mut on_text: impl FnMut(TextKind, String),
    ) -> Result<LlmResponse, LlmError> {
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
                } => on_text(TextKind::Message(MessageRole::Assistant), text),
                Event::Delta {
                    part: Part::Reasoning | Part::Summary,
                    text,
                    ..
                } => on_text(TextKind::Reasoning, text),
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
    }
}

#[derive(Default)]
pub struct CredentialStore(Mutex<BTreeMap<String, StoredCredential>>);

struct StoredCredential(Credential);

impl Drop for StoredCredential {
    fn drop(&mut self) {
        match &mut self.0 {
            Credential::ApiKey { api_key } => api_key.zeroize(),
            Credential::OAuth(oauth) => {
                if let Some(tokens) = &mut oauth.tokens {
                    tokens.access.zeroize();
                    tokens.refresh.zeroize();
                }
            }
            Credential::None => {}
        }
    }
}

impl CredentialStore {
    pub fn keep_provider_key(
        &self,
        provider: &str,
        mut key: ProviderKey,
    ) -> Result<(), Unavailable> {
        self.keep_owned(
            provider,
            StoredCredential(Credential::ApiKey {
                api_key: std::mem::take(&mut key.0),
            }),
        )
    }

    fn keep_owned(&self, provider: &str, credential: StoredCredential) -> Result<(), Unavailable> {
        self.0
            .lock()
            .map_err(|_| Unavailable("credential lock poisoned".into()))?
            .insert(provider.into(), credential);
        Ok(())
    }
}

impl Credentials for CredentialStore {
    fn read(&self, provider: &str) -> Result<Option<Credential>, Unavailable> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Unavailable("credential lock poisoned".into()))?
            .get(provider)
            .map(|credential| credential.0.clone()))
    }

    fn keep(&self, provider: &str, credential: &Credential) -> Result<(), Unavailable> {
        self.keep_owned(provider, StoredCredential(credential.clone()))
    }
    fn forget(&self, provider: &str) -> Result<(), Unavailable> {
        self.0
            .lock()
            .map_err(|_| Unavailable("credential lock poisoned".into()))?
            .remove(provider);
        Ok(())
    }
}

/// Transport fixtures contain raw provider bytes; parsing stays in octoii-ai.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct MockTransport {
    pub requests: Arc<Mutex<Vec<http::Request<bytes::Bytes>>>>,
    pub responses: Mutex<std::collections::VecDeque<Vec<bytes::Bytes>>>,
}

#[cfg(any(test, feature = "test-support"))]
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

    #[test]
    fn frozen_context_appends_after_the_static_instruction_and_tool_prefix() {
        use octoii_core::declarations::{ToolExposure, ToolSource};

        let request = LlmRequest {
            model: "fixture".into(),
            reasoning: None,
            system: "Static instructions".into(),
            frozen_context: "Skill\n\nStartup context".into(),
            messages: Vec::new(),
            tools: vec![ToolDeclaration {
                name: "execute".into(),
                description: "Run code".into(),
                input_schema: json!({}),
                output_schema: json!({}),
                exposure: ToolExposure::Platform,
                invocation: ToolInvocation::Direct,
                source: ToolSource::Native,
            }],
            max_output_tokens: 128,
        };
        let mut base = request.clone();
        base.frozen_context.clear();
        let base = base.vocabulary().instructions.unwrap();
        let first_turn = request.clone().vocabulary().instructions.unwrap();
        assert_eq!(first_turn, format!("{base}\n\nSkill\n\nStartup context"));
        let mut next_turn = request;
        next_turn
            .messages
            .push(LlmMessage::User("new content".into()));
        assert_eq!(next_turn.vocabulary().instructions.unwrap(), first_turn);
    }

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
        let provider = ModelProvider {
            models,
            files: Some(Arc::new(TestFiles)),
        };
        let mut deltas = Vec::new();
        let file = FileRef {
            reference: "sha256:fixture".into(),
            media_type: "image/png".into(),
            filename: None,
        };
        let request = LlmRequest {
            model: model.reference(),
            reasoning: None,
            system: "System".into(),
            frozen_context: String::new(),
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
        let result = provider
            .complete_turn(request, |kind, text| deltas.push((kind, text)))
            .await
            .unwrap();
        assert_eq!(result.text, "Hello");
        assert_eq!(result.usage.input_tokens, 20);
        assert_eq!(
            deltas,
            [(TextKind::Message(MessageRole::Assistant), "Hello".into())]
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
