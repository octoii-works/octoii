//! Host the execution node in the same process as the client.

use std::{path::PathBuf, rc::Rc, sync::Arc};

use crate::HubClient;
use futures_util::stream;
use octoii_ai::models::Models;
use octoii_client::{
    Backend, BackendConnection, Result, RuntimeEvent, RuntimeHandle, RuntimeOp, RuntimeReply,
    ipc::{OperationError, VaultOp},
};
use octoii_core::{secrets::Redacted, stream::LiveSubscription};
use siphon_store::RefWatchUpdate;
use tokio::task::JoinSet;

use crate::{
    ExecutionHost, LocalProfile, Node, NodeConfig,
    operations::{execute_op, write_embedded_vault},
};

pub struct RuntimeConfig {
    pub directory: PathBuf,
    pub node: NodeConfig,
    pub hub: Option<HubClient>,
    pub models: Option<Arc<Models>>,
}

impl RuntimeConfig {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            node: NodeConfig::default(),
            hub: None,
            models: None,
        }
    }
}

/// Open the profile and construct the execution host on the client worker thread.
pub async fn start(
    config: RuntimeConfig,
    host: impl FnOnce() -> Box<dyn ExecutionHost> + Send + 'static,
) -> Result<RuntimeHandle> {
    let RuntimeConfig {
        directory,
        node,
        hub,
        models,
    } = config;
    let profile_dir = directory.clone();
    RuntimeHandle::launch(directory, move |store| async move {
        let mut profile = LocalProfile::open(&profile_dir)
            .await
            .map_err(|error| match error {
                crate::Error::Uninitialized => octoii_client::Error::Uninitialized,
                other => OperationError::from(other).into(),
            })?;
        profile.observe_peer_paths(store);
        let device = profile.device_id();
        let cache = Arc::clone(profile.cache());
        let mut node = Node::new(profile, node, Rc::from(host()));
        if let Some(hub) = hub {
            node = node.with_hub(hub);
        }
        if let Some(models) = models {
            node = node.with_models(models);
        }
        let events = stream::unfold(node.watch_refs(), |mut watch| async move {
            let event = match watch.recv().await? {
                RefWatchUpdate::Head(head) => RuntimeEvent::ScopeChanged(head.scope_id),
                RefWatchUpdate::Resync { scope: Some(scope) } => RuntimeEvent::ScopeChanged(scope),
                RefWatchUpdate::Resync { scope: None } => RuntimeEvent::ScopesReset,
            };
            Some((Ok(event), watch))
        });
        Ok(BackendConnection {
            backend: Rc::new(EmbeddedBackend {
                node: Rc::new(node),
            }),
            events: Box::pin(events),
            device,
            status: None,
            cache: Some(cache),
        })
    })
    .await
}

struct EmbeddedBackend {
    node: Rc<Node>,
}

#[async_trait::async_trait(?Send)]
impl Backend for EmbeddedBackend {
    async fn execute(&self, op: RuntimeOp) -> Result<RuntimeReply> {
        Ok(execute_op(&self.node, op).await?)
    }

    async fn write_vault(&self, op: VaultOp, value: Redacted<String>) -> Result<RuntimeReply> {
        Ok(write_embedded_vault(&self.node, op, value).await?)
    }

    async fn subscribe_live(&self, thread: &str) -> Result<LiveSubscription> {
        self.node
            .profile()
            .thread(thread)
            .await
            .map_err(OperationError::from)?;
        Ok(self.node.live(thread).subscribe_with_snapshot())
    }

    async fn drain(&self, mut requests: JoinSet<()>) {
        while let Some(result) = requests.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "runtime request task failed");
            }
        }
        self.node.close_sessions().await;
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::node::tests::{TestHost, call, model_fixture, response, user_message, words};
    use bytes::Bytes;
    use octoii_client::{Error, NewThread, TurnOutcome};
    use octoii_core::permissions::Mode;
    use octoii_core::{
        agent::{AgentPhase, ApprovalDecision, ApprovalIntent, ThreadEvent},
        llm::{MockTransport, Transport},
        permissions::Sandbox,
    };
    use serde_json::json;
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn embedded_collect_new_binds_input_to_the_pending_request() {
        use octoii_core::{
            agent::{
                AgentState, ApprovalKind, ApprovalRequest, Invocation, SecretRequestMode,
                ToolApprovalRequirement, ToolEffectInput,
            },
            declarations::ToolCaller,
            llm::ToolCall,
            permissions::{Effect, Writes},
            routing::DeviceSelector,
            schema::{Audience, STATE, encode},
        };
        let transport = Arc::new(MockTransport::default());
        transport
            .responses
            .lock()
            .unwrap()
            .push_back(vec![response(words("settled"))]);
        let (models, references) = model_fixture(transport);
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Collect credential".into(),
                model: references[0].clone(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let label = "embedded-credential";
        let purpose = "Publish a fixture";
        let consumer = "fixture.publish @ https://example.test/mcp";
        let request = ApprovalRequest {
            id: "approval-embedded".into(),
            kind: ApprovalKind::SecretRequest {
                call: Box::new(ToolEffectInput {
                    call: ToolCall {
                        id: "request-embedded".into(),
                        name: "secret.request".into(),
                        arguments: json!({"label":label,"purpose":purpose,"consumer":consumer,"mode":"collect_new"}),
                    },
                    caller: ToolCaller::OctoiiNative,
                    invocation: Invocation::Host,
                    selector: DeviceSelector::Local,
                    writes: Writes::Workspace,
                    mode: Mode::Default,
                    approval_requirement: Some(
                        ToolApprovalRequirement::new(&Effect::RequestSecret, None).unwrap(),
                    ),
                    managed_approval: None,
                    approval: None,
                    idempotency: None,
                    audience: Audience::Root,
                    workspace_id: None,
                }),
                label: label.into(),
                purpose: purpose.into(),
                consumer: consumer.into(),
                mode: SecretRequestMode::CollectNew,
            },
            review_reason: None,
        };
        let scope = profile.scope(thread.scope_id).unwrap();
        let tx = scope.begin().await.unwrap();
        let at = profile.commit_time(tx.snapshot()).unwrap();
        let mut state = AgentState::default();
        state.phase = AgentPhase::WaitingApproval;
        state.active_turn_id = Some(1);
        state.pending_approval = Some(request.clone());
        let input = ThreadEvent::from(user_message(profile.device_id(), "Collect a credential"));
        siphon_durable::claim_and_commit_turn(
            &scope,
            tx,
            at.physical_ms,
            std::num::NonZeroU64::new(1).unwrap(),
            siphon_durable::TurnCommit {
                kv_ops: vec![siphon_durable::KvOp::Put {
                    key: Bytes::from_static(STATE),
                    value: encode(&state).unwrap(),
                }],
                event_appends: vec![
                    encode(&input).unwrap(),
                    encode(&ThreadEvent::ApprovalRequested(request.clone())).unwrap(),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        profile
            .set_secret("existing", "metadata-sentinel".into())
            .await
            .unwrap();
        drop((scope, profile));

        let mut config = RuntimeConfig::new(directory.path().to_owned());
        config.models = Some(models);
        let runtime = start(config, || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let store = runtime.reactive();
        assert_eq!(
            store
                .snapshot()
                .catalog
                .secret_names
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            ["existing"]
        );
        runtime
            .set_secret("after-start", "delta-sentinel".into())
            .await
            .unwrap();
        let mut projection = store.subscribe();
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            projection.wait_for(|snapshot| snapshot.catalog.secret_names.contains("after-start")),
        )
        .await
        .unwrap()
        .unwrap();
        let intent = ApprovalIntent::respond(&request, ApprovalDecision::Approve, None).unwrap();
        assert!(
            runtime
                .resolve_approval(&thread.id, intent.clone())
                .await
                .is_err()
        );
        let mut stale = request.clone();
        stale.review_reason = Some("Different request with the same ID".into());
        assert!(
            runtime
                .collect_secret(
                    &thread.id,
                    ApprovalIntent::respond(&stale, ApprovalDecision::Approve, None).unwrap(),
                    "stale-sentinel".into()
                )
                .await
                .is_err()
        );

        let outcome = runtime
            .collect_secret(&thread.id, intent, "embedded-vault-sentinel".into())
            .await
            .unwrap();
        let TurnOutcome::Complete(events) = outcome else {
            panic!("expected a local turn")
        };
        assert!(
            events
                .iter()
                .any(|(_, event)| matches!(event, ThreadEvent::ApprovalResolved(..)))
        );
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("embedded-vault-sentinel")
        );
        // The fixture has no configured consumer. A failed dispatch must never publish the staged label.
        assert!(!store.snapshot().catalog.secret_names.contains(label));
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn embedded_queue_starts_a_follow_up_without_an_active_request() {
        let fixture = Arc::new(MockTransport::default());
        fixture
            .responses
            .lock()
            .unwrap()
            .push_back(vec![response(words("answered"))]);
        let (models, references) = model_fixture(fixture);
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let device = profile.device_id();
        drop(profile);
        let mut config = RuntimeConfig::new(directory.path().to_owned());
        config.models = Some(models);
        let runtime = start(config, || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "Queued turn".into(),
                model: references[0].clone(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let mut projection = runtime.reactive().subscribe();
        runtime
            .queue_message(&thread.id, user_message(device, "queued input"))
            .await
            .unwrap();
        let projected = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            projection.wait_for(|projection| {
                projection.threads.get(&thread.id).is_some_and(|thread| {
                    thread.phase == AgentPhase::Idle && thread.events.values().any(|event| {
                        matches!(event.as_ref(), ThreadEvent::AssistantTurn(reply) if reply.text == "answered")
                    })
                })
            }),
        ).await.unwrap().unwrap();
        assert!(projected.threads[&thread.id].queued_messages.is_empty());
        drop(projected);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_closes_a_configured_mcp_session_with_no_tools() {
        use octoii_core::catalog::{McpConfig, McpTransport};
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for expected in [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "DELETE",
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let method = line.split_whitespace().next().unwrap().to_owned();
                let mut headers = BTreeMap::new();
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
                }
                assert_eq!(headers["authorization"], "Bearer fixture-token");
                if expected != "initialize" {
                    assert_eq!(headers["mcp-session-id"], "runtime-session");
                    assert_eq!(headers["mcp-protocol-version"], "2025-06-18");
                }
                let length = headers
                    .get("content-length")
                    .map_or(0, |len| len.parse().unwrap());
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let (status, extra, body) = if expected == "DELETE" {
                    assert_eq!(method, "DELETE");
                    ("204 No Content", "", String::new())
                } else {
                    assert_eq!(method, "POST");
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(request["method"], expected);
                    match expected {
                        "initialize" => (
                            "200 OK",
                            "Mcp-Session-Id: runtime-session\r\n",
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                "protocolVersion":"2025-06-18","capabilities":{"tools":{}},
                                "serverInfo":{"name":"fixture","version":"1"}
                            }})
                            .to_string(),
                        ),
                        "tools/list" => (
                            "200 OK",
                            "",
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{"tools":[]}})
                                .to_string(),
                        ),
                        _ => ("202 Accepted", "", String::new()),
                    }
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let mut stream = stream.into_inner();
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        profile
            .set_secret("mcp-fixture", "fixture-token".into())
            .await
            .unwrap();
        profile
            .set_mcp(
                "fixture",
                &McpConfig {
                    transport: McpTransport::Http {
                        endpoint,
                        bearer_secret: Some("mcp-fixture".into()),
                    },
                },
            )
            .await
            .unwrap();
        drop(profile);
        let runtime = start(RuntimeConfig::new(directory.path().into()), || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "MCP shutdown".into(),
                model: "fixture/not-configured".into(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(matches!(
                runtime.cancel(&thread.id).await.unwrap(),
                TurnOutcome::Complete(_)
            ));
            runtime.shutdown().await.unwrap();
            server.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_handle_submits_approves_streams_and_shuts_down_across_threads() {
        use futures_util::StreamExt;
        use octoii_core::{
            llm::{Body, TransportError},
            stream::LiveEvent,
        };
        use std::{sync::Mutex, time::Duration};
        use tokio::sync::oneshot;

        struct GatedReply {
            transport: MockTransport,
            finish: Mutex<Option<oneshot::Receiver<()>>>,
        }
        impl Transport for GatedReply {
            fn send(
                &self,
                request: http::Request<Bytes>,
            ) -> futures_util::future::BoxFuture<
                'static,
                std::result::Result<http::Response<Body>, TransportError>,
            > {
                let next = self.transport.send(request);
                let finish = if self.transport.requests.lock().unwrap().len() == 2 {
                    self.finish.lock().unwrap().take()
                } else {
                    None
                };
                Box::pin(async move {
                    let response = next.await?;
                    let Some(finish) = finish else {
                        return Ok(response);
                    };
                    let (parts, body) = response.into_parts();
                    let prefix = Bytes::from_static(b"data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"streamed result\"}\n\n");
                    let stream = futures_util::stream::iter([Ok(prefix)]).chain(
                        futures_util::stream::once(async move {
                            let _ = finish.await;
                            body
                        })
                        .flatten(),
                    );
                    Ok(http::Response::from_parts(parts, Box::pin(stream) as Body))
                })
            }
        }

        fn send_sync<T: Clone + Send + Sync>() {}
        send_sync::<RuntimeHandle>();
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let device = profile.device_id();
        drop(profile);
        let (allow_completion, finish) = oneshot::channel();
        let fixture = GatedReply {
            transport: MockTransport::default(),
            finish: Mutex::new(Some(finish)),
        };
        fixture.transport.responses.lock().unwrap().extend([
            vec![response(call(
                "execute",
                "question",
                json!({"code": "return await tools.thread.ask({prompt:'Continue?'});"}),
            ))],
            vec![response(words("streamed result"))],
        ]);
        let (models, references) = model_fixture(Arc::new(fixture));
        let mut config = RuntimeConfig::new(directory.path().to_owned());
        config.models = Some(models);
        let runtime = start(config, || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "Cross-thread commands".into(),
                model: references[0].clone(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let LiveSubscription {
            snapshot,
            mut receiver,
        } = runtime.subscribe_live(&thread.id).await.unwrap();
        assert!(snapshot.text.is_empty());
        assert!(
            !runtime
                .reactive()
                .snapshot()
                .threads
                .contains_key(&thread.id)
        );
        runtime.open_thread(&thread.id).await.unwrap();
        runtime.focus_thread(Some(thread.id.clone())).await.unwrap();
        runtime.focus_view(&thread.id, "main".into()).await.unwrap();
        let store = runtime.reactive();
        let initial = store.snapshot();
        assert_eq!(
            initial.window(store.window_id()).thread.as_deref(),
            Some(thread.id.as_str())
        );
        assert_eq!(
            initial.window(store.window_id()).focused_views[&thread.id],
            "main"
        );
        assert_eq!(
            initial.threads[&thread.id].meta.as_ref().unwrap().title,
            thread.title
        );
        assert_eq!(
            runtime.search("cross-thread").await.unwrap()[0].id,
            thread.id
        );
        let mut projection = store.subscribe();

        let submit = tokio::spawn({
            let runtime = runtime.clone();
            let thread = thread.id.clone();
            async move {
                runtime
                    .submit(&thread, user_message(device, "ask before continuing"))
                    .await
            }
        });
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), submit)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            TurnOutcome::Complete(_)
        ));
        let approval = {
            let waiting = tokio::time::timeout(
                Duration::from_secs(5),
                projection.wait_for(|p| {
                    p.threads
                        .get(&thread.id)
                        .is_some_and(|thread| thread.phase == AgentPhase::WaitingApproval)
                }),
            )
            .await
            .unwrap()
            .unwrap();
            waiting.threads[&thread.id]
                .pending_approval
                .as_ref()
                .unwrap()
                .clone()
        };
        let resolve = tokio::spawn({
            let runtime = runtime.clone();
            let thread = thread.id.clone();
            async move {
                runtime
                    .resolve_approval(
                        &thread,
                        ApprovalIntent::respond(
                            &approval,
                            ApprovalDecision::Approve,
                            Some("yes".into()),
                        )
                        .unwrap(),
                    )
                    .await
            }
        });
        let prefix = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let envelope = receiver.recv_envelope().await.unwrap();
                if matches!(&envelope.event, LiveEvent::TokenDelta(text) if text == "streamed result") {
                    break envelope;
                }
            }
        })
        .await
        .unwrap();
        let late = runtime.subscribe_live(&thread.id).await.unwrap();
        assert_eq!(late.snapshot.text, "streamed result");
        assert!(prefix.generation.is_some());
        assert_eq!(late.snapshot.generation, prefix.generation);
        assert!(late.snapshot.sequence >= prefix.sequence);
        allow_completion.send(()).unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), resolve)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let TurnOutcome::Complete(events) = completed else {
            panic!("approval was queued")
        };
        assert!(
            events
                .iter()
                .any(|(_, event)| matches!(event, ThreadEvent::ApprovalResolved(_)))
        );
        assert!(events.iter().any(|(_, event)| matches!(event, ThreadEvent::AssistantTurn(reply) if reply.text == "streamed result")));
        runtime.delete_thread(&thread.id).await.unwrap();
        assert!(!store.snapshot().threads.contains_key(&thread.id));
        assert!(store.snapshot().window(store.window_id()).thread.is_none());
        assert!(
            !store
                .snapshot()
                .window(store.window_id())
                .focused_views
                .contains_key(&thread.id)
        );
        runtime.shutdown().await.unwrap();
        assert!(matches!(
            runtime.open_thread(&thread.id).await,
            Err(Error::RuntimeStopped)
        ));
        assert!(LocalProfile::open(directory.path()).await.is_ok());
    }

    #[tokio::test]
    async fn stop_cancels_an_inflight_model_without_waiting_for_provider_timeouts() {
        use octoii_core::llm::{Body, TransportError};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::{
            pin::Pin,
            task::{Context as TaskContext, Poll},
        };
        struct PendingBody(Arc<AtomicBool>);
        impl futures_util::Stream for PendingBody {
            type Item = std::result::Result<Bytes, TransportError>;
            fn poll_next(
                self: Pin<&mut Self>,
                _: &mut TaskContext<'_>,
            ) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }
        impl Drop for PendingBody {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        struct PendingTransport {
            started: Arc<AtomicUsize>,
            dropped: Arc<AtomicBool>,
        }
        impl Transport for PendingTransport {
            fn send(
                &self,
                _: http::Request<Bytes>,
            ) -> futures_util::future::BoxFuture<
                'static,
                std::result::Result<http::Response<Body>, TransportError>,
            > {
                self.started.fetch_add(1, Ordering::AcqRel);
                let body: Body = Box::pin(PendingBody(Arc::clone(&self.dropped)));
                Box::pin(async move {
                    Ok(http::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(body)
                        .unwrap())
                })
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let device = profile.device_id();
        let started = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));

        drop(profile);
        let (models, references) = model_fixture(Arc::new(PendingTransport {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        }));
        let mut config = RuntimeConfig::new(directory.path().to_owned());
        config.models = Some(models);
        let runtime = start(config, || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "stop".into(),
                model: references[0].clone(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let work = async {
            let cancelling = async {
                while started.load(Ordering::Acquire) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
                assert!(matches!(
                    runtime.cancel(&thread.id).await.unwrap(),
                    TurnOutcome::Queued
                ));
            };
            let (result, ()) = tokio::join!(
                runtime.submit(&thread.id, user_message(device, "wait for the model")),
                cancelling
            );
            result.unwrap()
        };
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), work)
            .await
            .unwrap();
        assert!(dropped.load(Ordering::Acquire));
        let TurnOutcome::Complete(events) = outcome else {
            panic!("turn was queued")
        };
        assert!(
            events
                .iter()
                .any(|(_, event)| matches!(event, ThreadEvent::TurnCancelled))
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn embedded_checkpoint_revert_preserves_history_and_restores_model_context() {
        use crate::node::tests::models;
        use octoii_client::ReadProfile;

        let directory = tempfile::tempdir().unwrap();
        drop(LocalProfile::init(directory.path()).await.unwrap());
        let (models, transport, references) = models(vec![
            response(words("baseline response")),
            response(words("discarded response")),
            response(words("continued response")),
        ]);
        let mut config = RuntimeConfig::new(directory.path().to_owned());
        config.models = Some(models);
        let runtime = start(config, || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "Revert to a turn".into(),
                model: references[0].clone(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let device = runtime.device_id();
        for text in ["baseline message", "discarded message"] {
            assert!(matches!(
                runtime
                    .submit(&thread.id, user_message(device, text))
                    .await
                    .unwrap(),
                TurnOutcome::Complete(_)
            ));
        }
        let reader = ReadProfile::open(directory.path()).await.unwrap();
        let before = reader.history(&thread.id).await.unwrap();
        let checkpoints = reader.thread_checkpoints(&thread.id).await.unwrap();
        let [first, second] = checkpoints.as_slice() else {
            panic!("expected two turn checkpoints, got {checkpoints:?}");
        };
        assert!(first < second);
        runtime
            .revert_thread_checkpoint(&thread.id, *second)
            .await
            .unwrap();
        assert_eq!(transport.requests.lock().unwrap().len(), 2);

        let after = reader.history(&thread.id).await.unwrap();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(
            serde_json::to_vec(&after[..before.len()]).unwrap(),
            serde_json::to_vec(&before).unwrap()
        );
        assert!(matches!(after.last().unwrap().1,
            ThreadEvent::CheckpointReverted { turn_id, through }
                if turn_id == *second && through == *second - 1
        ));
        assert!(matches!(
            runtime
                .submit(&thread.id, user_message(device, "continue from baseline"))
                .await
                .unwrap(),
            TurnOutcome::Complete(_)
        ));
        let request = transport
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .body()
            .clone();
        let context = std::str::from_utf8(&request).unwrap();
        assert!(context.contains("baseline message"));
        assert!(context.contains("baseline response"));
        assert!(context.contains("continue from baseline"));
        assert!(!context.contains("discarded message"));
        assert!(!context.contains("discarded response"));
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn embedded_client_projects_open_threads_and_committed_updates() {
        let directory = tempfile::tempdir().unwrap();
        drop(LocalProfile::init(directory.path()).await.unwrap());
        let runtime = start(RuntimeConfig::new(directory.path().into()), || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "Initial".into(),
                model: "fixture/first".into(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        runtime.open_thread(&thread.id).await.unwrap();
        let store = runtime.reactive();
        assert_eq!(
            store.snapshot().threads[&thread.id]
                .meta
                .as_ref()
                .unwrap()
                .title,
            "Initial"
        );
        let mut updates = store.subscribe();
        runtime
            .configure_thread(&thread.id, "fixture/second".into(), Mode::Default)
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            updates.wait_for(|projection| {
                projection
                    .threads
                    .get(&thread.id)
                    .and_then(|thread| thread.meta.as_ref())
                    .is_some_and(|meta| meta.model == "fixture/second")
            }),
        )
        .await
        .unwrap()
        .unwrap();
        runtime.focus_thread(Some(thread.id.clone())).await.unwrap();
        runtime.focus_view(&thread.id, "view".into()).await.unwrap();
        runtime.delete_thread(&thread.id).await.unwrap();
        let removed = store.snapshot();
        assert!(!removed.threads.contains_key(&thread.id));
        assert!(
            !removed
                .window(store.window_id())
                .focused_views
                .contains_key(&thread.id)
        );
        assert!(removed.window(store.window_id()).thread.is_none());
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn embedded_client_pages_recent_history_without_reading_old_pack_leaves() {
        use octoii_client::ReadProfile;
        use octoii_core::{
            agent::AgentState,
            schema::{STATE, encode, event_key},
        };
        use siphon_durable::{KvOp, TurnCommit, claim_and_commit_turn};
        use siphon_store::ChunkStore;
        use std::num::NonZeroU64;

        let fixture = Arc::new(MockTransport::default());
        fixture
            .responses
            .lock()
            .unwrap()
            .push_back(vec![response(words("latest reply"))]);
        let (models, references) = model_fixture(fixture);
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let device = profile.device_id();
        let thread = profile
            .create_thread(NewThread {
                title: "Long transcript".into(),
                model: references[0].clone(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let end = 2048;
        let message = encode(&ThreadEvent::from(user_message(device, "Older message"))).unwrap();
        let signal = encode(&ThreadEvent::ThreadSignal(json!("settled"))).unwrap();
        let mut state = AgentState::default();
        state.active_window_start = end - 16;
        let event_appends = (1..=end)
            .map(|seq| {
                if seq % 2 == 1 {
                    message.clone()
                } else {
                    signal.clone()
                }
            })
            .collect();
        let base = scope.begin().await.unwrap();
        let at = profile.commit_time(base.snapshot()).unwrap();
        let receipt = claim_and_commit_turn(
            &scope,
            base,
            at.physical_ms,
            NonZeroU64::new(1).unwrap(),
            TurnCommit {
                kv_ops: vec![KvOp::Put {
                    key: Bytes::from_static(STATE),
                    value: encode(&state).unwrap(),
                }],
                event_appends,
                ..TurnCommit::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(receipt.event_cursor_range, Some(1..=end));
        let export = ReadProfile::open(directory.path()).await.unwrap();
        assert_eq!(
            export.history(&thread.id).await.unwrap().len(),
            end as usize
        );
        drop(export);

        drop(scope);
        drop(profile);

        let mut config = RuntimeConfig::new(directory.path().into());
        config.models = Some(models);
        let runtime = start(config, || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let store = runtime.reactive();
        runtime.focus_thread(Some(thread.id.clone())).await.unwrap();
        let recent = Arc::clone(&store.snapshot().threads[&thread.id]);
        assert_eq!(recent.events.len(), 96);
        let before = recent.history_before.unwrap();
        assert_eq!(before, end - 95);
        let (first, duplicate) = tokio::join!(
            runtime.load_older_history(&thread.id, before),
            runtime.load_older_history(&thread.id, before),
        );
        first.unwrap();
        duplicate.unwrap();
        let loaded = Arc::clone(&store.snapshot().threads[&thread.id]);
        let window = store.window_id();
        assert_eq!(loaded.transcript_before(window), Some(end - 191));
        assert_eq!(loaded.transcript_events(window).len(), 192);
        assert!(Arc::ptr_eq(&recent.events, &loaded.events));
        assert!(Arc::ptr_eq(
            &recent.events[&before],
            &loaded.transcript_events(window)[&before]
        ));

        let mut updates = store.subscribe();
        let TurnOutcome::Complete(committed) = runtime
            .submit(&thread.id, user_message(device, "New message"))
            .await
            .unwrap()
        else {
            panic!("turn was queued");
        };
        let last_committed = committed.last().unwrap().0;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            updates.wait_for(|projected| {
                projected.threads[&thread.id]
                    .events
                    .contains_key(&last_committed)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            store.snapshot().threads[&thread.id].transcript_before(window),
            loaded.transcript_before(window)
        );
        assert!(Arc::ptr_eq(
            &loaded.events[&before],
            &store.snapshot().threads[&thread.id].events[&before]
        ));

        runtime
            .load_older_history(&thread.id, loaded.transcript_before(window).unwrap())
            .await
            .unwrap();
        let before_trim = Arc::clone(&store.snapshot().threads[&thread.id]);
        assert_eq!(before_trim.transcript_events(window).len(), 288);
        assert_eq!(before_trim.transcript_after(window), Some(end));
        assert_eq!(before_trim.events.len(), 98);
        runtime.focus_thread(None).await.unwrap();
        let trimmed = Arc::clone(&store.snapshot().threads[&thread.id]);
        assert!(Arc::ptr_eq(
            trimmed.transcript_events(window),
            &trimmed.events
        ));
        assert_eq!(trimmed.events.len(), 98);
        assert!(Arc::ptr_eq(
            &before_trim.events[&(end + 1)],
            &trimmed.events[&(end + 1)]
        ));
        runtime.focus_thread(Some(thread.id.clone())).await.unwrap();
        runtime.trim_history(&thread.id).await.unwrap();
        assert!(Arc::ptr_eq(&trimmed, &store.snapshot().threads[&thread.id]));
        runtime.shutdown().await.unwrap();

        let profile = LocalProfile::open(directory.path()).await.unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let writer = scope.reader();
        let snapshot = writer.snapshot().await.unwrap();
        let tree = writer.tree(&snapshot);
        let old_key = event_key(512);
        let mut cap = snapshot.root().unwrap();
        let mut key = Vec::new();
        loop {
            let node = tree.load_node(cap.clone(), None).await.unwrap();
            let view = node.view();
            if view.level() == 0 {
                assert!(view.get(&old_key).is_some());
                writer.chunks().delete_batch(&[cap.id]).await.unwrap();
                break;
            }
            let child = (0..view.len())
                .find(|&index| {
                    view.entry(index, &mut key).unwrap();
                    key.as_slice() >= old_key.as_ref()
                })
                .unwrap();
            cap = view.child_cap(child).unwrap();
        }
        drop(scope);
        drop(profile);
        let export = ReadProfile::open(directory.path()).await.unwrap();
        assert!(matches!(
            export.history(&thread.id).await,
            Err(Error::Agent(octoii_core::agent::AgentError::Db(
                siphon_db::DbError::Store(siphon_store::StoreError::MissingChunk(_))
            )))
        ));

        let runtime = start(RuntimeConfig::new(directory.path().into()), || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        runtime.open_thread(&thread.id).await.unwrap();
        let store = runtime.reactive();
        let recent = Arc::clone(&store.snapshot().threads[&thread.id]);
        assert_eq!(recent.events.len(), 96);
        let before = recent.history_before.unwrap();
        assert_eq!(before, end - 93);
        runtime
            .load_older_history(&thread.id, before)
            .await
            .unwrap();
        assert_eq!(
            store.snapshot().threads[&thread.id].transcript_before(store.window_id()),
            Some(end - 189)
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn embedded_client_evicts_old_idle_threads_and_rebinds_current_state() {
        use octoii_core::catalog::{ThreadStatus, thread_key};

        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let mut threads = Vec::new();
        for index in 0..14 {
            threads.push(
                profile
                    .create_thread(NewThread {
                        title: format!("Thread {index}"),
                        model: "fixture/first".into(),
                        mode: Mode::Default,
                        workspace: None,
                    })
                    .await
                    .unwrap(),
            );
        }
        for (thread, status) in threads[1..3]
            .iter_mut()
            .zip([ThreadStatus::Running, ThreadStatus::WaitingApproval])
        {
            thread.status = status;
            profile
                .set_catalog(thread_key(&thread.id), thread)
                .await
                .unwrap();
        }
        drop(profile);

        let runtime = start(RuntimeConfig::new(directory.path().into()), || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let foreground = &threads[0].id;
        let cold = &threads[3].id;
        runtime
            .focus_thread(Some(foreground.clone()))
            .await
            .unwrap();
        let other_window = runtime.for_window();
        other_window.focus_thread(Some(cold.clone())).await.unwrap();
        runtime.focus_view(cold, "saved".into()).await.unwrap();
        for thread in &threads[1..] {
            runtime.open_thread(&thread.id).await.unwrap();
        }
        let store = runtime.reactive();
        let both = store.snapshot();
        assert_eq!(both.threads.len(), 14);
        assert!(both.is_visible(cold) && both.is_visible(foreground));
        let mut changes = store.subscribe();
        drop(other_window);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            changes.wait_for(|p| !p.threads.contains_key(cold)),
        )
        .await
        .unwrap()
        .unwrap();
        let projection = store.snapshot();
        assert_eq!(projection.catalog.threads.len(), 14);
        assert_eq!(projection.threads.len(), 13);
        assert!(
            threads[..3]
                .iter()
                .all(|thread| projection.threads.contains_key(&thread.id))
        );
        assert!(!projection.threads.contains_key(cold));
        assert_eq!(
            projection.window(store.window_id()).focused_views[cold],
            "saved"
        );

        runtime
            .configure_thread(cold, "fixture/second".into(), Mode::Default)
            .await
            .unwrap();
        assert!(!store.snapshot().threads.contains_key(cold));
        runtime.open_thread(cold).await.unwrap();
        let reopened = store.snapshot();
        assert_eq!(
            reopened.threads[cold].meta.as_ref().unwrap().model,
            "fixture/second"
        );
        assert!(!reopened.threads.contains_key(&threads[4].id));
        assert_eq!(
            reopened.window(store.window_id()).thread.as_ref(),
            Some(foreground)
        );
        assert_eq!(
            reopened.window(store.window_id()).focused_views[cold],
            "saved"
        );
        runtime.shutdown().await.unwrap();
    }
}
