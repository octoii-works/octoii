use std::{
    io,
    sync::{Arc, Mutex},
};

use octoii_ai::{
    catalogue::{Model, split_reference},
    driver::{Call, Connection, Driver},
    drivers,
    models::{Host, Models, Provider},
    transport::Network,
};
use octoii_core::{TextKind, declarations::ToolDeclaration};
use octoii_protocol::settings::{ProviderKey, ReasoningEffort};

use crate::{
    HostClock, Result,
    llm::{
        CredentialStore, Files, LlmMessage, LlmRequest, LlmResponse, ModelProvider, provider_effort,
    },
};

const DEFAULT_MODEL: &str = "openai/gpt-6.1-sol";

/// An authorized model connection for one Builtin Proc.
#[derive(Clone)]
pub struct BuiltinModel(Arc<ConnectionState>);

struct ConnectionState {
    models: Arc<Models>,
    provider: String,
    selection: Mutex<Selection>,
}

struct Selection {
    reference: String,
    effort: Option<ReasoningEffort>,
    context_percent: Option<u8>,
}

impl BuiltinModel {
    pub async fn open(
        configured: Option<(Arc<Models>, String)>,
        preferred: Option<String>,
        role_model: Option<&str>,
    ) -> Result<Self> {
        Self::open_with_key(configured, preferred, role_model, None).await
    }

    pub async fn open_with_key(
        configured: Option<(Arc<Models>, String)>,
        preferred: Option<String>,
        role_model: Option<&str>,
        stored_key: Option<ProviderKey>,
    ) -> Result<Self> {
        let (models, model) = if let Some((models, model)) = configured {
            (models, preferred.unwrap_or(model))
        } else {
            let model = builtin_model_reference(preferred);
            let (name, _) =
                split_reference(&model).ok_or_else(|| invalid("model must be provider/name"))?;
            let driver = builtin_driver(name).ok_or_else(|| invalid("unknown Builtin provider"))?;
            let credentials = Arc::new(CredentialStore::default());
            match driver.connection() {
                Connection::ApiKey { variable } => {
                    let api_key = stored_key
                        .or_else(|| environment_key(variable))
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                format!("{variable} is required by this model"),
                            )
                        })?;
                    credentials
                        .keep_provider_key(name, api_key)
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
        let model = if let Some(role) = role_model {
            let allowed = split_reference(&model).map(|(provider, _)| provider);
            let selected = split_reference(role).map(|(provider, _)| provider);
            if selected.is_none() || selected != allowed {
                return Err(invalid(
                    "an Agent role may select only a model of its authorized provider",
                ));
            }
            role.to_owned()
        } else {
            model
        };
        let model_entry = models.model(&model).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("unknown model {model}"))
        })?;
        Ok(Self(Arc::new(ConnectionState {
            models,
            provider: model_entry.provider,
            selection: Mutex::new(Selection {
                reference: model,
                effort: None,
                context_percent: None,
            }),
        })))
    }

    pub fn selection(&self) -> (String, Option<ReasoningEffort>, Option<u8>) {
        let selection = self.0.selection.lock().expect("Builtin model selection");
        (
            selection.reference.clone(),
            selection.effort,
            selection.context_percent,
        )
    }

    pub fn choices(&self) -> Vec<Model> {
        self.0
            .models
            .models()
            .into_iter()
            .filter(|model| model.provider == self.0.provider)
            .collect()
    }

    pub fn selected_model(&self) -> Option<Model> {
        self.0.models.model(&self.selection().0)
    }

    pub fn efforts(model: &Model) -> Vec<ReasoningEffort> {
        let Some(reasoning) = &model.reasoning else {
            return Vec::new();
        };
        [
            ReasoningEffort::None,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Xhigh,
            ReasoningEffort::Max,
        ]
        .into_iter()
        .filter(|effort| {
            (!reasoning.mandatory || *effort != ReasoningEffort::None)
                && reasoning
                    .efforts
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(&provider_effort(*effort)))
        })
        .collect()
    }

    pub fn select(&self, reference: &str, effort: Option<ReasoningEffort>) -> Result<()> {
        let Some(model) = self
            .0
            .models
            .model(reference)
            .filter(|model| model.provider == self.0.provider)
        else {
            return Err(invalid(
                "model is unavailable from this Proc's authorized provider",
            ));
        };
        if effort.is_some_and(|effort| !Self::efforts(&model).contains(&effort)) {
            return Err(invalid(
                "the selected model does not support this reasoning effort",
            ));
        }
        let mut selection = self.0.selection.lock().expect("Builtin model selection");
        if selection.reference != reference || selection.effort != effort {
            *selection = Selection {
                reference: reference.into(),
                effort,
                context_percent: None,
            };
        }
        Ok(())
    }

    pub async fn complete(
        &self,
        system: String,
        messages: Vec<LlmMessage>,
        tools: Vec<ToolDeclaration>,
        on_text: impl FnMut(TextKind, String),
    ) -> Result<LlmResponse> {
        self.complete_with_files(system, messages, tools, None, on_text)
            .await
    }

    pub async fn complete_with_files(
        &self,
        system: String,
        messages: Vec<LlmMessage>,
        tools: Vec<ToolDeclaration>,
        files: Option<Arc<dyn Files>>,
        on_text: impl FnMut(TextKind, String),
    ) -> Result<LlmResponse> {
        let (reference, effort, _) = self.selection();
        let context_length = self
            .0
            .models
            .model(&reference)
            .and_then(|model| model.context_length);
        let provider = ModelProvider {
            models: self.0.models.clone(),
            files,
        };
        let response = provider
            .complete_turn(
                LlmRequest {
                    model: reference.clone(),
                    reasoning: effort,
                    system,
                    messages,
                    tools,
                    max_output_tokens: 4096,
                },
                on_text,
            )
            .await
            .map_err(io::Error::other)?;
        let context_percent = context_length
            .filter(|length| *length > 0)
            .and_then(|length| {
                let tokens = response.context_tokens.or_else(|| {
                    (response.usage.input_tokens > 0).then_some(response.usage.input_tokens)
                })?;
                Some(((u128::from(tokens) * 100 / u128::from(length)).min(100)) as u8)
            });
        let mut selection = self.0.selection.lock().expect("Builtin model selection");
        if selection.reference == reference && selection.effort == effort {
            selection.context_percent = context_percent;
        }
        Ok(response)
    }
}

pub const BUILTIN_PROVIDERS: &[&str] = &[
    "openai",
    "openrouter",
    "deepseek",
    "xai",
    "meta",
    "anthropic",
    "ollama",
    "lmstudio",
    "zai",
    "google",
];

pub fn builtin_provider(name: &str) -> Option<(&'static str, bool, bool)> {
    let driver = builtin_driver(name)?;
    Some((
        driver.name(),
        matches!(driver.connection(), Connection::ApiKey { .. }),
        matches!(name, "ollama" | "lmstudio")
            || (cfg!(unix) && matches!(name, "openai" | "anthropic")),
    ))
}

pub fn builtin_model_reference(preferred: Option<String>) -> String {
    preferred
        .or_else(|| std::env::var("OCTOII_MODEL").ok())
        .unwrap_or_else(|| DEFAULT_MODEL.into())
}

fn environment_key(variable: &str) -> Option<ProviderKey> {
    std::env::var(variable)
        .ok()
        .map(ProviderKey)
        .filter(|key| !key.0.trim().is_empty())
}

pub fn builtin_environment_configured(name: &str) -> bool {
    builtin_driver(name).is_some_and(|driver| match driver.connection() {
        Connection::ApiKey { variable } => environment_key(variable).is_some(),
        _ => false,
    })
}

pub async fn check_builtin_provider(name: &str, stored_key: Option<ProviderKey>) -> Result<()> {
    let driver = builtin_driver(name)
        .filter(|_| builtin_provider(name).is_some_and(|(_, _, can_check)| can_check))
        .ok_or_else(|| invalid("this provider does not support a connection check"))?;
    #[cfg(unix)]
    if let Connection::ApiKey { variable } = driver.connection() {
        let key = stored_key
            .or_else(|| environment_key(variable))
            .ok_or_else(|| {
                invalid("Configure the provider API key before checking its connection")
            })?;
        let openai = name == "openai";
        return tokio::task::spawn_blocking(move || check_cloud_model_endpoint(openai, key))
            .await
            .map_err(|_| io::Error::other("The provider connection check could not finish"))?;
    }
    #[cfg(not(unix))]
    let _ = stored_key;
    let call = Call {
        provider: name.into(),
        settings: Default::default(),
        credentials: Arc::new(CredentialStore::default()),
        transport: Arc::new(Network::default()),
        files: None,
        now_ms: 0,
    };
    match driver.list(&call).await {
        Ok(Some(_)) => Ok(()),
        _ => Err(io::Error::other(
            "The provider did not return its model list",
        )),
    }
}

#[cfg(unix)]
fn check_cloud_model_endpoint(openai: bool, key: ProviderKey) -> Result<()> {
    use std::time::Duration;
    use ureq::http::HeaderValue;
    use zeroize::Zeroizing;

    let bearer = openai.then(|| Zeroizing::new(format!("Bearer {}", key.0)));
    let value = bearer
        .as_ref()
        .map_or(key.0.as_str(), |bearer| bearer.as_str());
    let mut header =
        HeaderValue::from_str(value).map_err(|_| invalid("Invalid provider API key"))?;
    header.set_sensitive(true);
    let base = if openai {
        drivers::OPENAI.base_url
    } else {
        drivers::ANTHROPIC.base_url
    };
    let endpoint = format!("{base}/models");
    let client: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(4)))
        .build()
        .into();
    let request = client.get(endpoint);
    let request = if openai {
        request.header("authorization", header)
    } else {
        request
            .header("x-api-key", header)
            .header(
                "anthropic-version",
                octoii_ai::protocols::anthropic::API_VERSION,
            )
            .header("content-type", "application/json")
    };
    match request.call() {
        Ok(response) if response.status().is_success() => Ok(()),
        Err(ureq::Error::StatusCode(401 | 403)) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Provider denied access to its model list",
        )),
        _ => Err(io::Error::other(
            "The provider did not return its model list",
        )),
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
