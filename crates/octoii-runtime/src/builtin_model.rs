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
        self.complete_with_files(system, "", messages, tools, None, on_text)
            .await
    }

    pub async fn complete_with_files(
        &self,
        system: String,
        frozen_context: &str,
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
                    frozen_context: frozen_context.to_owned(),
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
        return check_cloud_model_endpoint(openai, key).await;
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
async fn check_cloud_model_endpoint(openai: bool, key: ProviderKey) -> Result<()> {
    let base = if openai {
        drivers::OPENAI.base_url
    } else {
        drivers::ANTHROPIC.base_url
    };
    let endpoint = url::Url::parse(&format!("{base}/models"))
        .map_err(|_| invalid("Invalid provider model list endpoint"))?;
    check_cloud_models(
        &crate::https::HttpsClient::mozilla()?,
        &endpoint,
        openai,
        key,
    )
    .await
}

#[cfg(unix)]
fn provider_probe_request(
    openai: bool,
    key: ProviderKey,
) -> Result<hyper::Request<http_body_util::Full<hyper::body::Bytes>>> {
    use hyper::{
        Method, Request,
        body::Bytes,
        header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
    };

    let secret = if openai {
        ProviderKey(format!("Bearer {}", key.0))
    } else {
        key
    };
    // The header owns zeroizing storage so its source buffer is wiped when
    // Hyper finishes with it, including on errors or cancellation.
    let mut authorization = HeaderValue::from_maybe_shared(Bytes::from_owner(secret))
        .map_err(|_| invalid("Invalid provider API key"))?;
    authorization.set_sensitive(true);
    let request = Request::builder().method(Method::GET);
    let request = if openai {
        request.header(AUTHORIZATION, authorization)
    } else {
        request
            .header("x-api-key", authorization)
            .header(
                "anthropic-version",
                octoii_ai::protocols::anthropic::API_VERSION,
            )
            .header(CONTENT_TYPE, "application/json")
    };
    Ok(request
        .body(http_body_util::Full::new(Bytes::new()))
        .expect("constant provider probe headers"))
}

#[cfg(unix)]
async fn check_cloud_models(
    client: &crate::https::HttpsClient,
    endpoint: &url::Url,
    openai: bool,
    key: ProviderKey,
) -> Result<()> {
    use hyper::StatusCode;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(4);
    let status = client
        .request(
            endpoint,
            provider_probe_request(openai, key)?,
            deadline,
            async |response| Ok(response.status()),
        )
        .await?;
    match status {
        status if status.is_success() => Ok(()),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(io::Error::new(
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

#[cfg(all(test, unix))]
mod https_probe_tests {
    use super::*;
    use crate::https::tests::TlsFixture;
    use futures_util::stream;
    use http_body_util::{Full, StreamBody};
    use hyper::{
        Response, StatusCode,
        body::{Bytes, Frame},
        header::{AUTHORIZATION, LOCATION},
    };
    use std::{convert::Infallible, time::Duration};

    const TEST_KEY: &str = "probe-key-sentinel";

    #[tokio::test]
    async fn cloud_probe_sends_a_sensitive_header_without_following_redirects() {
        for (openai, name, value) in [
            (true, AUTHORIZATION.as_str(), "Bearer probe-key-sentinel"),
            (false, "x-api-key", TEST_KEY),
        ] {
            let request = provider_probe_request(openai, ProviderKey(TEST_KEY.into())).unwrap();
            let header = &request.headers()[name];
            assert_eq!(header, value);
            assert!(header.is_sensitive());
            assert!(!format!("{request:?}").contains(TEST_KEY));

            let redirect = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let location = format!("http://{}/elsewhere", redirect.local_addr().unwrap());
            let fixture = TlsFixture::serve(move |request| {
                let location = location.clone();
                async move {
                    assert_eq!(request.uri().path(), "/models");
                    assert_eq!(request.headers()[name], value);
                    Response::builder()
                        .status(StatusCode::TEMPORARY_REDIRECT)
                        .header(LOCATION, location)
                        .body(Full::new(Bytes::from_static(b"private-provider-reply")))
                        .unwrap()
                }
            })
            .await;

            let mut endpoint = fixture.endpoint.clone();
            endpoint.set_path("/models");
            let failure = check_cloud_models(
                &fixture.client,
                &endpoint,
                openai,
                ProviderKey(TEST_KEY.into()),
            )
            .await
            .unwrap_err();
            assert_eq!(failure.kind(), io::ErrorKind::Other);
            let detail = format!("{failure:?}");
            assert!(!detail.contains(TEST_KEY));
            assert!(!detail.contains("private-provider-reply"));
            assert!(
                tokio::time::timeout(Duration::from_millis(25), redirect.accept())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn cloud_probe_returns_from_headers_before_body_data() {
        let fixture = TlsFixture::serve(|_| async {
            Response::new(StreamBody::new(stream::pending::<
                std::result::Result<Frame<Bytes>, Infallible>,
            >()))
        })
        .await;
        tokio::time::timeout(
            Duration::from_secs(2),
            check_cloud_models(
                &fixture.client,
                &fixture.endpoint,
                true,
                ProviderKey(TEST_KEY.into()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
    }
}
