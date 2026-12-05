use std::{io, sync::Arc};

use octoii_ai::{
    driver::{Connection, Driver},
    drivers,
    models::{Host, Models, Provider},
    transport::Network,
};
use octoii_core::{
    TextKind,
    declarations::ToolDeclaration,
    llm::{
        Credential, CredentialStore, Credentials, LlmMessage, LlmRequest, LlmResponse,
        ModelProvider,
    },
};

use crate::{HostClock, Result};

const DEFAULT_MODEL: &str = "openai/gpt-6.1-sol";

/// An authorized model connection for one Builtin Proc.
pub struct BuiltinModel {
    ai: ModelProvider,
    model: String,
}

impl BuiltinModel {
    pub async fn open(configured: Option<(Arc<Models>, String)>) -> Result<Self> {
        let (models, model) = if let Some(configuration) = configured {
            configuration
        } else {
            let model = std::env::var("OCTOII_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into());
            let (name, _) = model
                .split_once('/')
                .ok_or_else(|| invalid("model must be provider/name"))?;
            let driver = builtin_driver(name).ok_or_else(|| invalid("unknown Builtin provider"))?;
            let credentials = Arc::new(CredentialStore::default());
            match driver.connection() {
                Connection::ApiKey { variable } => {
                    let api_key = std::env::var(variable)
                        .ok()
                        .filter(|key| !key.trim().is_empty())
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                format!("{variable} is required by this model"),
                            )
                        })?;
                    credentials
                        .keep(name, &Credential::ApiKey { api_key })
                        .map_err(|_| invalid("cannot install provider credential"))?;
                }
                Connection::Server => {}
                Connection::SignIn | Connection::Agent { .. } => {
                    return Err(invalid(
                        "the selected provider needs a separate authorized account",
                    ));
                }
            }
            let clock = HostClock::new();
            let models = Arc::new(Models::new(
                Host {
                    credentials,
                    transport: Arc::new(Network::default()),
                    new_id: Arc::new(|| hex::encode(rand::random::<[u8; 16]>())),
                    clock: Arc::new(move || i64::try_from(clock.now_ms()).unwrap_or(i64::MAX)),
                },
                vec![Provider::of(driver)],
                octoii_ai::catalogue::bundled(),
            ));
            if models.model(&model).is_none() {
                models.refresh().await;
            }
            (models, model)
        };
        if models.model(&model).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown model {model}"),
            ));
        }
        Ok(Self {
            ai: ModelProvider {
                models,
                files: None,
            },
            model,
        })
    }

    pub async fn complete(
        &self,
        system: String,
        messages: Vec<LlmMessage>,
        tools: Vec<ToolDeclaration>,
        on_text: impl FnMut(TextKind, String),
    ) -> Result<LlmResponse> {
        self.ai
            .complete_turn(
                LlmRequest {
                    model: self.model.clone(),
                    reasoning: None,
                    system,
                    messages,
                    tools,
                    max_output_tokens: 4096,
                },
                on_text,
            )
            .await
            .map_err(io::Error::other)
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn builtin_driver(name: &str) -> Option<Arc<dyn Driver>> {
    Some(match name {
        "openai" => Arc::new(drivers::OPENAI),
        "openrouter" => Arc::new(drivers::OPENROUTER),
        "deepseek" => Arc::new(drivers::DEEPSEEK),
        "xai" => Arc::new(drivers::XAI),
        "meta" => Arc::new(drivers::META),
        "anthropic" => Arc::new(drivers::ANTHROPIC),
        "ollama" => Arc::new(drivers::OLLAMA),
        "lmstudio" => Arc::new(drivers::LMSTUDIO),
        "zai" => Arc::new(drivers::ZAI),
        "google" => Arc::new(drivers::GOOGLE),
        _ => return None,
    })
}
