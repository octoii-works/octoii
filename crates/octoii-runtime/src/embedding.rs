//! Host the execution node in the same process as the client.

use std::{path::PathBuf, rc::Rc, sync::Arc};

use futures_util::stream;
use octoii_ai::models::Models;
use octoii_client::{
    Backend, BackendConnection, Result, RuntimeEvent, RuntimeHandle, RuntimeOp, RuntimeReply,
    ipc::OperationError,
};
use octoii_core::stream::LiveSubscription;
use octoii_edge::EdgeSyncClient;
use tokio::task::JoinSet;

use crate::{ExecutionHost, LocalProfile, Node, NodeConfig, operations::execute_op};

pub struct RuntimeConfig {
    pub directory: PathBuf,
    pub node: NodeConfig,
    pub hub: Option<EdgeSyncClient>,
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
            let head = watch.recv().await?;
            Some((Ok(RuntimeEvent::ScopeChanged(head.scope_id)), watch))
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
        agent::{AgentPhase, ApprovalDecision, ApprovalResolution, ThreadEvent},
        llm::{MockTransport, Transport},
        permissions::Sandbox,
    };
    use serde_json::json;
    use std::collections::BTreeMap;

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
                "question",
                "question",
                json!({"prompt":"Continue?"}),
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
        assert_eq!(initial.foreground.as_deref(), Some(thread.id.as_str()));
        assert_eq!(initial.focused_views[&thread.id], "main");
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
                .id
                .clone()
        };
        let resolve = tokio::spawn({
            let runtime = runtime.clone();
            let thread = thread.id.clone();
            async move {
                runtime
                    .resolve_approval(
                        &thread,
                        ApprovalResolution {
                            id: approval,
                            decision: ApprovalDecision::Approve,
                            answer: Some("yes".into()),
                        },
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
        assert!(store.snapshot().foreground.is_none());
        assert!(!store.snapshot().focused_views.contains_key(&thread.id));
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
        assert!(!removed.focused_views.contains_key(&thread.id));
        assert!(removed.foreground.is_none());
        runtime.shutdown().await.unwrap();
    }
}
