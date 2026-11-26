use std::sync::Arc;

use bytes::Bytes;
use octoii_ai::{
    driver::Driver,
    drivers,
    models::{Host, Models, Provider},
    transport::Network,
};
use octoii_core::{
    agent::{LlmTurnInput, read_timeline},
    catalog::{ProviderConfig, ProviderProtocol, provider_key},
    compaction::{self, Window},
    extension::Context,
    llm::{
        AiProvider, Credential, CredentialStore, Credentials, LlmError, LlmMessage, LlmProvider,
        LlmRequest,
    },
    schema::{decode, encode},
    stream::LiveEvent,
};

use crate::{Error, LocalProfile, Result, history::history};

use super::ThreadRunner;

pub(crate) struct ModelSession {
    pub(super) ai: AiProvider,
    pub(super) model: String,
    credentials: Arc<CredentialStore>,
    secret: Option<String>,
    provider: String,
}
impl ModelSession {
    pub(super) async fn persist(&self, profile: &LocalProfile) -> Result<()> {
        if let Some(secret) = &self.secret
            && let Some(credential) = self
                .credentials
                .read(&self.provider)
                .map_err(|_| Error::InvalidService("credential unavailable"))?
        {
            let previous = profile.secret(secret).await?.map(|record| {
                serde_json::from_str::<Credential>(&record.value).unwrap_or(Credential::ApiKey {
                    api_key: record.value,
                })
            });
            if previous.as_ref() != Some(&credential) {
                profile
                    .set_secret(secret, serde_json::to_string(&credential)?)
                    .await?;
            }
        }
        Ok(())
    }
}
impl ThreadRunner {
    pub(crate) async fn provider(&self, reference: &str) -> Result<ModelSession> {
        if let Some(models) = &self.models {
            if models.model(reference).is_none() {
                return Err(Error::MissingProvider(reference.into()));
            }
            return Ok(ModelSession {
                ai: AiProvider {
                    models: Arc::clone(models),
                    files: None,
                },
                model: reference.into(),
                credentials: Arc::new(CredentialStore::default()),
                secret: None,
                provider: String::new(),
            });
        }
        let (name, id) = reference
            .split_once('/')
            .ok_or_else(|| Error::MissingProvider(reference.into()))?;
        let config: Option<ProviderConfig> = self.profile.catalog_value(provider_key(name)).await?;
        let mut provider =
            if let Some(registered) = self.registrar.providers.iter().find(|p| p.id == name) {
                registered.clone()
            } else {
                let driver: Arc<dyn Driver> = match config.as_ref().map(|c| c.protocol) {
                    Some(ProviderProtocol::Responses) => Arc::new(drivers::OPENAI),
                    Some(ProviderProtocol::Anthropic) => Arc::new(drivers::ANTHROPIC),
                    Some(ProviderProtocol::Ollama) => Arc::new(drivers::OLLAMA),
                    Some(ProviderProtocol::OpenAiCompatible) => {
                        let mut driver = drivers::OLLAMA;
                        driver.id = "openai";
                        driver.name = "OpenAI compatible";
                        driver.base_url = "https://api.openai.com/v1";
                        driver.connection = octoii_ai::driver::Connection::ApiKey {
                            variable: "OPENAI_API_KEY",
                        };
                        Arc::new(driver)
                    }
                    None => match name {
                        "openai" => Arc::new(drivers::OPENAI),
                        "anthropic" => Arc::new(drivers::ANTHROPIC),
                        "ollama" => Arc::new(drivers::OLLAMA),
                        _ => return Err(Error::MissingProvider(name.into())),
                    },
                };
                Provider::of(driver)
            };
        provider.id = name.into();
        if let Some(config) = &config {
            provider.settings.base_url = Some(config.endpoint.clone());
        }
        let credentials = Arc::new(CredentialStore::default());
        let secret = config
            .as_ref()
            .map(|c| c.secret.clone())
            .unwrap_or_else(|| name.into());
        let record = self.profile.secret(&secret).await?;
        if let Some(record) = &record {
            let credential =
                serde_json::from_str(&record.value).unwrap_or_else(|_| Credential::ApiKey {
                    api_key: record.value.clone(),
                });
            credentials
                .keep(name, &credential)
                .map_err(|_| Error::InvalidService("credential unavailable"))?;
        } else if matches!(
            provider.driver.connection(),
            octoii_ai::driver::Connection::ApiKey { .. } | octoii_ai::driver::Connection::SignIn
        ) {
            return Err(Error::MissingProvider(secret));
        }
        let models = Arc::new(Models::new(
            Host {
                credentials: credentials.clone(),
                transport: Arc::new(Network::default()),
                new_id: Arc::new(|| {
                    use std::sync::atomic::{AtomicU64, Ordering};
                    static ID: AtomicU64 = AtomicU64::new(0);
                    format!("octoii-{}", ID.fetch_add(1, Ordering::Relaxed))
                }),
                clock: Arc::new(|| {
                    use std::time::{SystemTime, UNIX_EPOCH};
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as i64
                }),
            },
            vec![provider],
            octoii_ai::catalogue::bundled(),
        ));
        if models.model(reference).is_none() {
            models.refresh().await;
        }
        if models.model(reference).is_none() {
            return Err(Error::MissingProvider(format!("{name}/{id}")));
        }
        Ok(ModelSession {
            ai: AiProvider {
                models,
                files: None,
            },
            model: reference.into(),
            credentials,
            secret: record.map(|_| secret),
            provider: name.into(),
        })
    }
    pub(super) async fn llm(&self, payload: &[u8]) -> Result<Bytes> {
        let input: LlmTurnInput = decode(payload)?;
        let snapshot = self.scope.reader().snapshot().await?;
        let timeline = read_timeline(self.scope.reader(), &snapshot)
            .await?
            .into_iter()
            .filter(|(s, _)| *s <= input.through_seq)
            .collect::<Vec<_>>();
        let window =
            Window::new(&timeline, input.active_window_start).with_initiating_user(input.turn_id);
        let mut provider = self.provider(&input.model).await?;
        if compaction::is_full(
            &window,
            provider
                .ai
                .model(&provider.model)
                .and_then(|m| m.context_length),
        ) && compaction::cut(&window).is_some()
        {
            return Err(Error::Provider(LlmError::ContextOverflow));
        }
        let mut messages = history(window.entries().map(|(_, e)| e));
        if let Some(recap) = window.recap {
            messages.insert(
                0,
                LlmMessage::User(format!("Previous context recap:\n{recap}")),
            );
        }
        let limits = provider
            .ai
            .model(&provider.model)
            .map(|model| model.limits)
            .unwrap_or_default();
        let files = self.files(&mut messages, limits).await?;
        provider.ai.files = Some(Arc::new(files));
        let context = self
            .registrar
            .context(&Context {
                thread_id: &self.metadata.thread_id,
                workspace: self.effective_root.as_deref(),
            })
            .await
            .map_err(Error::Extension)?;
        let tools = self
            .registrar
            .tools
            .values()
            .filter(|tool| tool.audience().admits(input.audience))
            .map(|tool| tool.declaration())
            .collect();
        let turn_live = self.live.for_generation(input.through_seq);
        turn_live.publish(LiveEvent::TurnStateChanged {
            phase: "running_llm".into(),
        });
        let response = provider
            .ai
            .complete_turn(
                LlmRequest {
                    model: provider.model.clone(),
                    system: format!("You are Octoii, a local-first personal assistant.\n{context}"),
                    messages,
                    tools,
                    max_output_tokens: 4096,
                },
                &turn_live,
            )
            .await?;
        provider.persist(&self.profile).await?;
        let encoded = encode(&response)?;
        if encoded.len() > 48 * 1024 {
            return Err(Error::InvalidService(
                "model response exceeds the durable event budget",
            ));
        }
        Ok(encoded)
    }
}
