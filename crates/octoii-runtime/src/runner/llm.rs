use std::sync::Arc;

use bytes::Bytes;
use octoii_ai::{
    driver::{Connection, Driver},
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
        LlmRequest, ReasoningEffort,
    },
    schema::encode,
    stream::LiveEvent,
};
use siphon_durable::Clock;

use crate::{Error, LocalProfile, Result, history::history};

use super::{ThreadRunner, catalogue::openrouter_models};

pub(crate) struct ModelSession {
    pub(super) ai: AiProvider,
    pub(super) model: String,
    pub(super) reasoning: Option<ReasoningEffort>,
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
            let previous = profile
                .secret(secret)
                .await?
                .map(|record| decode_credential(&record.value));
            if previous.as_ref() != Some(&credential) {
                profile
                    .set_secret(secret, serde_json::to_string(&credential)?)
                    .await?;
            }
        }
        Ok(())
    }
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

fn decode_credential(value: &str) -> Credential {
    serde_json::from_str(value).unwrap_or_else(|_| Credential::ApiKey {
        api_key: value.into(),
    })
}

fn initial_credential(
    stored: Option<&str>,
    secret: &str,
    connection: Connection,
    environment: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<Credential>> {
    if let Some(stored) = stored {
        return Ok(Some(decode_credential(stored)));
    }
    match connection {
        Connection::ApiKey { variable } => environment(variable)
            .filter(|key| !key.trim().is_empty())
            .map(|api_key| Some(Credential::ApiKey { api_key }))
            .ok_or_else(|| Error::MissingProvider(secret.into())),
        Connection::SignIn => Err(Error::MissingProvider(secret.into())),
        Connection::Server | Connection::Agent { .. } => Ok(None),
    }
}

impl ThreadRunner {
    pub(crate) async fn provider(&self, reference: &str) -> Result<ModelSession> {
        let reasoning = self.profile.preferences().await?.reasoning_for(reference);
        if let Some(models) = &self.models {
            if models.model(reference).is_none() {
                return Err(Error::UnknownModel(reference.into()));
            }
            return Ok(ModelSession {
                ai: AiProvider {
                    models: Arc::clone(models),
                    files: None,
                },
                model: reference.into(),
                reasoning,
                credentials: Arc::new(CredentialStore::default()),
                secret: None,
                provider: String::new(),
            });
        }
        let (name, id) = reference
            .split_once('/')
            .ok_or_else(|| Error::MissingProvider(reference.into()))?;
        let config: Option<ProviderConfig> = self.profile.catalog_value(provider_key(name)).await?;
        let mut provider = if let Some(registered) =
            self.registrar.providers.iter().find(|p| p.id == name)
        {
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
                    driver.connection = Connection::ApiKey {
                        variable: "OPENAI_API_KEY",
                    };
                    Arc::new(driver)
                }
                None => builtin_driver(name).ok_or_else(|| Error::MissingProvider(name.into()))?,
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
        if let Some(credential) = initial_credential(
            record.as_ref().map(|record| record.value.as_str()),
            &secret,
            provider.driver.connection(),
            |name| std::env::var(name).ok(),
        )? {
            credentials
                .keep(name, &credential)
                .map_err(|_| Error::InvalidService("credential unavailable"))?;
        }
        let mut catalogue = octoii_ai::catalogue::bundled();
        if provider.catalogue == "openrouter"
            && !catalogue
                .iter()
                .any(|model| model.provider == provider.catalogue && model.id == id)
            && let Some(model) = self
                .openrouter_catalogue
                .get_or_try_init(openrouter_models)
                .await?
                .iter()
                .find(|model| model.id == id)
        {
            catalogue.push(model.clone());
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
            catalogue,
        ));
        if models.model(reference).is_none() {
            models.refresh().await;
        }
        if models.model(reference).is_none() {
            return Err(Error::UnknownModel(reference.into()));
        }
        Ok(ModelSession {
            ai: AiProvider {
                models,
                files: None,
            },
            model: reference.into(),
            reasoning,
            credentials,
            secret: record.map(|_| secret),
            provider: name.into(),
        })
    }
    pub(crate) async fn native_reason(&self, input: LlmTurnInput) -> Result<Bytes> {
        if let Some(root) = self.effective_root.as_deref()
            && self.workspace_host == self.profile.device_id()
            && let Err(error) = self
                .profile
                .begin_workspace_baseline(&self.metadata.thread_id, input.turn_id, root)
                .await
        {
            tracing::warn!(thread = %self.metadata.thread_id, %error, "workspace baseline unavailable");
        }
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
            .tool_declarations((&self.metadata.driver_binding).into(), input.audience)
            .cloned()
            .collect();
        let turn_live = self.live.for_generation(input.through_seq);
        turn_live.publish(LiveEvent::TurnStateChanged {
            phase: "running_llm".into(),
        });
        let started_ms = self.profile.clock().now_ms();
        let response = provider
            .ai
            .complete_turn(
                LlmRequest {
                    model: provider.model.clone(),
                    reasoning: provider.reasoning,
                    system: format!(
                        "You are Octoii, a local-first personal assistant.\n\
                         Reference a durable view with [title](octoii-view://VIEW_ID), an artifact with [title](octoii-artifact://ARTIFACT_ID), and a thread with [title](octoii-thread://THREAD_ID). \
                         To show a view card or artifact chip, write :::view{{id=VIEW_ID}} or :::artifact{{id=ARTIFACT_ID}} on its own line followed by ::: on the next line. \
                         Leave a blank line between the directive and surrounding Markdown. Use the exact ID returned by the tool.\n\n{context}"
                    ),
                    messages,
                    tools,
                    max_output_tokens: 4096,
                },
                &turn_live,
            )
            .await;
        turn_live.publish(LiveEvent::TurnStateChanged {
            phase: if response.is_ok() {
                "llm_finished"
            } else {
                "llm_failed"
            }
            .into(),
        });
        let mut response = response?;
        response.model_id = Some(provider.model.clone());
        response.duration_ms = Some(self.profile.clock().now_ms().saturating_sub(started_ms));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_driver_uses_its_canonical_id() {
        for id in [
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
        ] {
            assert_eq!(builtin_driver(id).unwrap().id(), id);
        }
        assert!(builtin_driver("unknown").is_none());
    }

    #[test]
    fn vault_credentials_precede_the_declared_environment_key() {
        let connection = drivers::OPENROUTER.connection();
        let stored = initial_credential(Some("from-vault"), "openrouter", connection, |_| {
            panic!("read the environment despite having a vault credential");
        })
        .unwrap();
        assert_eq!(
            stored,
            Some(Credential::ApiKey {
                api_key: "from-vault".into()
            })
        );

        let environment = initial_credential(None, "openrouter", connection, |variable| {
            assert_eq!(variable, "OPENROUTER_API_KEY");
            Some("from-environment".into())
        })
        .unwrap();
        assert_eq!(
            environment,
            Some(Credential::ApiKey {
                api_key: "from-environment".into()
            })
        );
        assert!(matches!(
            initial_credential(None, "openrouter", connection, |_| Some(String::new())),
            Err(Error::MissingProvider(name)) if name == "openrouter"
        ));
    }
}
