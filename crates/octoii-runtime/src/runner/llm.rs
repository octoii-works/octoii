use std::sync::Arc;

use bytes::Bytes;
use octoii_ai::{
    driver::{Connection, Driver},
    drivers,
    models::{Host, Models, Provider},
    transport::Network,
};
use octoii_core::{
    agent::{LlmTurnInput, read_window_events},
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

/// Provider connection for a single Proc. The caller supplies its authorized context.
pub struct BuiltinModel(ModelSession);

impl BuiltinModel {
    pub(crate) async fn open(
        profile: &LocalProfile,
        models: Option<&Arc<Models>>,
        catalogue: &tokio::sync::OnceCell<Vec<octoii_ai::catalogue::Model>>,
    ) -> Result<Self> {
        let preferences = profile.preferences().await?;
        let model =
            ModelSession::resolve(profile, preferences.model(), models, &[], catalogue).await?;
        Ok(Self(model))
    }

    pub async fn complete(
        &self,
        profile: &LocalProfile,
        system: String,
        messages: Vec<LlmMessage>,
        tools: Vec<octoii_core::declarations::ToolDeclaration>,
        live: &octoii_core::stream::LiveEventBus,
    ) -> Result<octoii_core::llm::LlmResponse> {
        let response = self
            .0
            .ai
            .complete_turn(
                LlmRequest {
                    model: self.0.model.clone(),
                    reasoning: self.0.reasoning,
                    system,
                    messages,
                    tools,
                    max_output_tokens: 4096,
                },
                live,
            )
            .await?;
        self.0.persist(profile).await?;
        Ok(response)
    }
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
                .map(|record| record.value.with(|value| decode_credential(value)));
            if previous.as_ref() != Some(&credential) {
                profile
                    .set_secret(secret, serde_json::to_string(&credential)?.into())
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

impl ModelSession {
    pub(crate) async fn resolve(
        profile: &LocalProfile,
        reference: &str,
        models: Option<&Arc<Models>>,
        registered: &[Provider],
        openrouter_catalogue: &tokio::sync::OnceCell<Vec<octoii_ai::catalogue::Model>>,
    ) -> Result<Self> {
        let reasoning = profile.preferences().await?.reasoning_for(reference);
        if let Some(models) = models {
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
        let config: Option<ProviderConfig> = profile.catalog_value(provider_key(name)).await?;
        let mut provider = if let Some(registered) = registered.iter().find(|p| p.id == name) {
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
        let record = profile.secret(&secret).await?;
        let resolve = |stored: Option<&str>| {
            initial_credential(stored, &secret, provider.driver.connection(), |name| {
                std::env::var(name).ok()
            })
        };
        let credential = match &record {
            Some(record) => record.value.with(|value| resolve(Some(value)))?,
            None => resolve(None)?,
        };
        if let Some(credential) = credential {
            credentials
                .keep(name, &credential)
                .map_err(|_| Error::InvalidService("credential unavailable"))?;
        }
        let mut catalogue = octoii_ai::catalogue::bundled();
        if provider.catalogue == "openrouter"
            && !catalogue
                .iter()
                .any(|model| model.provider == provider.catalogue && model.id == id)
            && let Some(model) = openrouter_catalogue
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
}

impl ThreadRunner {
    pub(crate) async fn provider(&self, reference: &str) -> Result<ModelSession> {
        ModelSession::resolve(
            &self.profile,
            reference,
            self.models.as_ref(),
            &self.registrar.providers,
            &self.openrouter_catalogue,
        )
        .await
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
        let timeline = read_window_events(
            self.scope.reader(),
            &snapshot,
            input.active_window_start..=input.through_seq,
            self.context_read_mode,
        )
        .await?;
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
        let mut messages = provider_messages(&window);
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

fn provider_messages(window: &Window<'_>) -> Vec<LlmMessage> {
    let mut messages = history(window.entries().map(|(_, event)| event));
    if let Some(recap) = window.recap {
        messages.insert(
            0,
            LlmMessage::User(format!("Previous context recap:\n{recap}")),
        );
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{cell::Cell, collections::BTreeMap, num::NonZeroU64};

    use crate::ContextReadMode;
    use octoii_client::NewThread;
    use octoii_core::{
        agent::{MessagePart, ThreadEvent, UserMessage},
        compaction::Cut,
        llm::{InputContent, LlmResponse, ToolCall},
        permissions::Mode,
    };
    use serde_json::json;
    use siphon_db::{BlobLink, KeyRange, ScopeSnapshot};
    use siphon_durable::{DurableReader, TurnCommit, archive_events, claim_and_commit_turn};
    use siphon_store::ScopeId;

    struct CountReads<'a> {
        scope: &'a crate::LocalScope,
        hot_rows: Cell<usize>,
        archive_payload_bytes: Cell<usize>,
    }

    impl DurableReader for CountReads<'_> {
        fn id(&self) -> ScopeId {
            self.scope.id()
        }

        async fn get_at(
            &self,
            snapshot: &ScopeSnapshot,
            key: &[u8],
        ) -> siphon_db::Result<Option<siphon_db::Value>> {
            self.scope.get_at(snapshot, key).await
        }

        async fn range_at(
            &self,
            snapshot: &ScopeSnapshot,
            range: KeyRange,
        ) -> siphon_db::Result<BTreeMap<Bytes, Bytes>> {
            self.scope.range_at(snapshot, range).await
        }

        async fn scan_at(
            &self,
            snapshot: &ScopeSnapshot,
            range: KeyRange,
        ) -> siphon_db::Result<Vec<(Bytes, Bytes)>> {
            let rows = self.scope.scan_at(snapshot, range).await?;
            self.hot_rows.set(self.hot_rows.get() + rows.len());
            Ok(rows)
        }

        async fn read_blob_at(
            &self,
            snapshot: &ScopeSnapshot,
            link: &BlobLink,
            offset: u64,
            len: usize,
        ) -> siphon_db::Result<Bytes> {
            if offset > 0 {
                self.archive_payload_bytes
                    .set(self.archive_payload_bytes.get() + len);
            }
            self.scope
                .reader()
                .read_blob_at(snapshot, link, offset, len)
                .await
        }
    }

    #[tokio::test]
    async fn compacted_window_reads_only_retained_input_and_suffix_for_each_checkpoint_branch() {
        let root = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(root.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "bounded window".into(),
                model: "openai/test".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let user = |text: &str| {
            ThreadEvent::from(UserMessage {
                parts: vec![MessagePart::Content(InputContent::text(text))],
                active_view: None,
                sender_device: profile.device_id(),
            })
        };
        let start = 257;
        let recap = |summary: &str, from, through, kept_user| ThreadEvent::CompactionRecap {
            cut: Cut {
                from,
                through,
                kept_user: Some(kept_user),
            },
            summary: summary.into(),
        };
        let call = ToolCall {
            id: "one".into(),
            name: "read".into(),
            arguments: json!({}),
        };
        let original = encode(&user("original initiating input")).unwrap();
        let boundary = encode(&ThreadEvent::AssistantTurn(LlmResponse {
            text: "retained assistant call".into(),
            tool_calls: vec![call.clone()],
            ..Default::default()
        }))
        .unwrap();
        let mut events = vec![encode(&ThreadEvent::TurnCancelled).unwrap(); start as usize - 1];
        events[0] = original.clone();
        events.push(boundary.clone());
        events.extend(
            [
                ThreadEvent::ToolResult {
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    output: json!("retained tool result"),
                    is_error: false,
                    interrupted: false,
                    view_id: None,
                    duration_ms: None,
                    file_diff: None,
                },
                recap("original recap", start, start - 1, 1),
                user("alternate initiating input"),
                ThreadEvent::AssistantTurn(LlmResponse {
                    text: "alternate retained step".into(),
                    ..Default::default()
                }),
                recap("alternate recap", start + 4, start + 1, start + 3),
                user("abandoned turn on the alternate branch"),
                ThreadEvent::CheckpointReverted {
                    turn_id: start + 3,
                    through: start + 2,
                },
                user("first restoration"),
                ThreadEvent::CheckpointReverted {
                    turn_id: start + 6,
                    through: start + 5,
                },
                user("second restoration"),
                user("later input outside dispatch"),
            ]
            .iter()
            .map(|event| encode(event).unwrap()),
        );
        let now = profile.clock().now_ms();
        let claim = claim_and_commit_turn(
            &scope,
            scope.begin().await.unwrap(),
            now,
            NonZeroU64::new(60_000).unwrap(),
            TurnCommit {
                event_appends: events,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let archived = archive_events(&scope, start + 1, claim.epoch, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(archived.segment.end_seq, start);

        let snapshot = scope.reader().snapshot().await.unwrap();
        let content = |text| LlmMessage::Content(vec![InputContent::text(text)]);
        for (window_start, through, hot_rows, archive_bytes, expected) in [
            (
                start,
                start + 8,
                8,
                original.len() + boundary.len(),
                vec![
                    LlmMessage::User("Previous context recap:\noriginal recap".into()),
                    content("original initiating input"),
                    LlmMessage::Assistant {
                        text: "retained assistant call".into(),
                        tool_calls: vec![call.clone()],
                    },
                    LlmMessage::Tool {
                        call_id: call.id.clone(),
                        output: vec![InputContent::text(
                            json!("retained tool result").to_string(),
                        )],
                        is_error: false,
                    },
                    content("first restoration"),
                ],
            ),
            (
                start + 4,
                start + 10,
                8,
                0,
                vec![
                    LlmMessage::User("Previous context recap:\nalternate recap".into()),
                    content("alternate initiating input"),
                    LlmMessage::Assistant {
                        text: "alternate retained step".into(),
                        tool_calls: vec![],
                    },
                    content("second restoration"),
                ],
            ),
        ] {
            let counted = CountReads {
                scope: &scope,
                hot_rows: Cell::default(),
                archive_payload_bytes: Cell::default(),
            };
            let range = window_start..=through;
            let loaded =
                read_window_events(&counted, &snapshot, range.clone(), ContextReadMode::Bounded)
                    .await
                    .unwrap();
            assert_eq!(counted.hot_rows.get(), hot_rows);
            assert_eq!(counted.archive_payload_bytes.get(), archive_bytes);

            let window = Window::new(&loaded, window_start).with_initiating_user(through);
            let full = read_window_events(&scope, &snapshot, range, ContextReadMode::FullHistory)
                .await
                .unwrap();
            assert_eq!(full.len(), through as usize);
            assert_eq!(full.last().unwrap().0, through);
            let reference = Window::new(&full, window_start).with_initiating_user(through);
            let messages = provider_messages(&window);
            assert_eq!(messages, expected);
            assert_eq!(messages, provider_messages(&reference));
            assert_eq!(compaction::tokens(&window), compaction::tokens(&reference));
            assert_eq!(compaction::cut(&window), compaction::cut(&reference));
            assert_eq!(
                compaction::requested_cut(&window),
                compaction::requested_cut(&reference)
            );
        }
    }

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
