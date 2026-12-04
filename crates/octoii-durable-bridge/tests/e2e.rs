#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

use std::net::SocketAddr;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use http::HeaderMap;
use octoii_durable_bridge::{
    CapabilityBridge, CapabilityPolicy, ObjectStoreConfig, SiphonEffectRunner, SiphonObjectLocator,
    SiphonObjectStore, scope_id, wait_for_events,
};
use octoii_durable_contract::{
    Action, ActorKind, AuthContext, ContractError, Cursor, EventStream, ObjectId, StreamFrame,
};
use octoii_durable_object::{
    DurableObject, EffectId as ObjectEffectId, EffectOutcome, ObjectError, ObjectNamespace,
    ObjectState, ObjectStore, ObjectTx,
};
use octoii_durable_server::http::{AuthExtractor, ServerConfig, serve};
use octoii_durable_server::{CapabilityGuard, EventSender, Router, event_channel};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use siphon_db::{InlineWorkPool, NodeCache, Scope, ScopeConfig, ScopeReader};
use siphon_durable::{EffectId, EffectRunner};
use siphon_store::{
    ChunkStore, CipherSuite, Codec, DeviceId, EncryptedChunkAccess, MemStore, PackStore, Padding,
    Permission, RefStore, RequestContext, RequestReplayGuard, ScopeId, ScopeKey, SignedRequest,
    StaticMembership,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;

const TENANT: &str = "bridge-test";
const KEY: &str = "counter";
const VALUE: &str = "value";
const ACCESS_SCOPE: &str = "counter:access";
const AUTHORIZATION: &str = "Bridge test session";
const WAIT: Duration = Duration::from_secs(10);

#[derive(Deserialize, Serialize)]
enum Command {
    Add(i64),
    Read,
    Fail,
    RunEffect {
        id: String,
        kind: String,
        payload: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum Event {
    Changed(i64),
    Echoed(Vec<u8>),
    Interrupted(String),
}

struct Counter;

impl DurableObject for Counter {
    const NAMESPACE: &'static str = "bridge-e2e";
    type Command = Command;
    type Reply = i64;
    type Event = Event;

    fn on_start(_id: ObjectId, _state: &ObjectState) -> Result<Self, ObjectError> {
        Ok(Self)
    }

    fn on_command(
        &mut self,
        command: Command,
        tx: &mut ObjectTx<'_, Event>,
    ) -> Result<i64, ObjectError> {
        let current = tx.get::<i64>(VALUE)?.unwrap_or_default();
        match command {
            Command::Add(delta) => {
                let next = current + delta;
                tx.put(VALUE, &next)?;
                tx.emit(Event::Changed(next))?;
                Ok(next)
            }
            Command::Read => Ok(current),
            Command::Fail => {
                tx.put(VALUE, &1000)?;
                tx.emit(Event::Changed(1000))?;
                Err(ContractError::bad_request("rejected turn").into())
            }
            Command::RunEffect { id, kind, payload } => {
                tx.schedule_effect_bytes(ObjectEffectId::new(id), kind, payload.into_bytes());
                Ok(current)
            }
        }
    }

    fn on_effect_finished(
        &mut self,
        id: ObjectEffectId,
        outcome: EffectOutcome,
        tx: &mut ObjectTx<'_, Event>,
    ) -> Result<(), ObjectError> {
        let event = match outcome {
            EffectOutcome::Completed(bytes) => Event::Echoed(bytes),
            EffectOutcome::Interrupted => Event::Interrupted(id.0),
            EffectOutcome::Failed(error) => return Err(ObjectError::Storage(error)),
        };
        tx.emit(event)?;
        Ok(())
    }
}

fn object_id() -> ObjectId {
    ObjectId::new(Counter::NAMESPACE, KEY)
}

struct CounterAction;

impl Action for CounterAction {
    const PATH: &'static str = "/api/counter";
    const DESCRIPTION: &'static str = "Update a durable counter";
    const REQUIRED_SCOPES: &'static [&'static str] = &[ACCESS_SCOPE];
    type Input = Command;
    type Output = i64;
}

struct CounterEvents;

impl EventStream for CounterEvents {
    const PATH: &'static str = "/events/counter";
    const REQUIRED_SCOPES: &'static [&'static str] = &[ACCESS_SCOPE];
    type Params = Value;
    type Event = Event;
}

#[derive(Default)]
struct EffectProbe {
    waiting: Notify,
    stopped: Notify,
    starts: AtomicUsize,
    stops: AtomicUsize,
}

struct PendingEffect(Arc<EffectProbe>);

impl Drop for PendingEffect {
    fn drop(&mut self) {
        self.0.stops.fetch_add(1, Ordering::SeqCst);
        self.0.stopped.notify_one();
    }
}

struct Runner {
    scope: ScopeId,
    probe: Arc<EffectProbe>,
}

impl EffectRunner for Runner {
    async fn run(
        &self,
        scope: ScopeId,
        _id: EffectId,
        kind: Bytes,
        payload: Bytes,
    ) -> Result<Bytes, Bytes> {
        assert_eq!(scope, self.scope);
        match kind.as_ref() {
            b"echo" => Ok(payload),
            b"hold" => {
                let _pending = PendingEffect(Arc::clone(&self.probe));
                self.probe.starts.fetch_add(1, Ordering::SeqCst);
                self.probe.waiting.notify_one();
                std::future::pending().await
            }
            _ => Err(Bytes::from_static(b"fixture received an unexpected effect")),
        }
    }
}

struct VerifiedSession(AuthContext);

impl AuthExtractor for VerifiedSession {
    fn extract(&self, headers: &HeaderMap) -> AuthContext {
        if headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            == Some(AUTHORIZATION)
        {
            self.0.clone()
        } else {
            AuthContext::anonymous()
        }
    }
}

fn verified_session(scope: ScopeId) -> (Arc<dyn CapabilityGuard>, VerifiedSession) {
    let signing_key = SigningKey::from_bytes(&[91; 32]);
    let writer = DeviceId(signing_key.verifying_key().to_bytes());
    let mut membership = StaticMembership::new();
    membership.set_permissions(scope, writer, [Permission::Write]);
    let guard = CapabilityBridge::new(move |actor| {
        (actor.device_id == writer && actor.scope_id == scope)
            .then(|| CapabilityPolicy::new(ActorKind::Human, vec![ACCESS_SCOPE.to_owned()]))
    });
    let inputs = RequestContext {
        scope_id: scope,
        required: Permission::Write,
        action: 1,
        payload_digest: [74; 32],
    };
    let mut request = SignedRequest {
        version: SignedRequest::VERSION,
        scope_id: scope,
        key_epoch: 0,
        auth_ref: None,
        action: inputs.action,
        timestamp_ms: 100,
        nonce: [1; 16],
        payload_digest: inputs.payload_digest,
        writer,
        signature: [0; 64],
    };
    request.sign(&signing_key).unwrap();
    let mut replay = RequestReplayGuard::new(20, 16);
    let context = guard
        .bind_request(&mut replay, &membership, &request, &inputs, 100)
        .unwrap();
    assert!(
        guard
            .bind_request(&mut replay, &membership, &request, &inputs, 100)
            .is_err()
    );
    (Arc::new(guard), VerifiedSession(context))
}

struct WatchJob {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for WatchJob {
    fn drop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        let result = self.thread.take().unwrap().join();
        if !std::thread::panicking() {
            result.expect("SSE watch worker panicked");
        }
    }
}

type WatchJobs = Arc<Mutex<Vec<WatchJob>>>;

struct App<B> {
    namespace: ObjectNamespace<Counter>,
    backend: Arc<B>,
    writer_seed: u8,
    watch_jobs: WatchJobs,
}

async fn stream_events<B: ChunkStore + RefStore>(
    scope: &FixtureScope<B>,
    sender: EventSender<Event>,
    mut cursor: Cursor,
) {
    while !sender.is_closed() {
        let frames = wait_for_events(scope, cursor).await.unwrap();
        if frames.is_empty() {
            return;
        }
        for frame in frames {
            cursor = frame.cursor;
            let event = serde_json::from_slice(&frame.payload).unwrap();
            if sender.send(StreamFrame { cursor, event }).await.is_err() {
                return;
            }
        }
    }
}

impl<B: ChunkStore + RefStore + Send + Sync + 'static> App<B> {
    fn watch(&self, sender: EventSender<Event>, cursor: Cursor) {
        let backend = Arc::clone(&self.backend);
        let writer_seed = self.writer_seed;
        let (stop, stopped) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let scope = fixture_scope(backend, scope_id(TENANT, &object_id()), writer_seed);
            futures_executor::block_on(async {
                tokio::select! {
                    _ = stopped => {}
                    _ = stream_events(&scope, sender, cursor) => {}
                }
            });
        });
        self.watch_jobs.lock().unwrap().push(WatchJob {
            stop: Some(stop),
            thread: Some(thread),
        });
    }
}

async fn start_server<B: ChunkStore + RefStore + Send + Sync + 'static>(
    store: Arc<dyn ObjectStore>,
    backend: Arc<B>,
    writer_seed: u8,
    probe: &Arc<EffectProbe>,
    watch_jobs: &WatchJobs,
) -> SocketAddr {
    let scope = scope_id(TENANT, &object_id());
    let worker_probe = Arc::clone(probe);
    let runner = SiphonEffectRunner::spawn(scope, NonZeroUsize::new(8).unwrap(), move || Runner {
        scope,
        probe: worker_probe,
    })
    .unwrap();
    let state = Arc::new(App {
        namespace: ObjectNamespace::<Counter>::new(store)
            .with_locator(Arc::new(SiphonObjectLocator::local(TENANT)))
            .with_effect_runner(Arc::new(runner)),
        backend,
        writer_seed,
        watch_jobs: Arc::clone(watch_jobs),
    });
    let (guard, auth) = verified_session(scope);
    let router = Router::<App<B>>::new()
        .with_guard(guard)
        .object_namespace(Counter::NAMESPACE, "Siphon test counter")
        .action::<CounterAction, _, _>(|state, command| async move {
            let stub = state.namespace.get(KEY).await.map_err(contract_error)?;
            stub.call(command).await.map_err(contract_error)
        })
        .stream::<CounterEvents, _, _>(|state, _, since| async move {
            // Activate the actor so recovery can append Interrupted. The live
            // delivery thread follows the durable cursor via the scope DeltaRing.
            state.namespace.get(KEY).await.map_err(contract_error)?;
            let (sender, receiver) = event_channel(8);
            state.watch(sender, since);
            Ok(receiver)
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(serve(
        listener,
        Arc::new(router),
        state,
        ServerConfig {
            auth: Arc::new(auth),
            ..ServerConfig::default()
        },
    ));
    address
}

fn contract_error(error: ObjectError) -> ContractError {
    match error {
        ObjectError::Handler(error) => error,
        error => ContractError::internal(error.to_string()),
    }
}

type HttpSocket = BufReader<TcpStream>;

async fn request(address: SocketAddr, raw: String) -> (u16, Vec<String>, HttpSocket) {
    timeout(WAIT, async {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(raw.as_bytes()).await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        let status = line
            .split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = Vec::new();
        loop {
            line.clear();
            assert_ne!(
                stream.read_line(&mut line).await.unwrap(),
                0,
                "truncated HTTP head"
            );
            if line == "\r\n" {
                break;
            }
            headers.push(line.trim_end().to_ascii_lowercase());
        }
        (status, headers, stream)
    })
    .await
    .expect("HTTP response head exceeded its deadline")
}

async fn chunk(stream: &mut HttpSocket) -> Option<Vec<u8>> {
    let mut size = String::new();
    stream.read_line(&mut size).await.unwrap();
    let len = usize::from_str_radix(size.trim_end(), 16).expect("valid HTTP chunk size");
    if len == 0 {
        return None;
    }
    assert!(len < 64 * 1024, "unexpected fixture response size");
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await.unwrap();
    let mut suffix = [0; 2];
    stream.read_exact(&mut suffix).await.unwrap();
    assert_eq!(&suffix, b"\r\n");
    Some(bytes)
}

async fn post_json(
    address: SocketAddr,
    path: &str,
    body: Value,
    authorization: Option<&str>,
) -> (u16, Value) {
    let body = serde_json::to_string(&body).unwrap();
    let mut auth = String::new();
    if let Some(authorization) = authorization {
        auth = format!("Authorization: {authorization}\r\n");
    }
    let raw = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    let (status, headers, mut stream) = request(address, raw).await;
    let body = timeout(WAIT, async {
        let mut response = Vec::new();
        if headers
            .iter()
            .any(|header| header == "transfer-encoding: chunked")
        {
            while let Some(bytes) = chunk(&mut stream).await {
                response.extend(bytes);
            }
        } else {
            stream.read_to_end(&mut response).await.unwrap();
        }
        serde_json::from_slice(&response).unwrap()
    })
    .await
    .expect("HTTP response body exceeded its deadline");
    (status, body)
}

async fn action(address: SocketAddr, command: Command) -> i64 {
    let (status, body) = post_json(
        address,
        CounterAction::PATH,
        json!(command),
        Some(AUTHORIZATION),
    )
    .await;
    assert_eq!(status, 200, "action failed: {body}");
    body.as_i64().unwrap()
}

async fn subscribe(address: SocketAddr, since: Option<Cursor>) -> HttpSocket {
    let cursor = since
        .map(|cursor| format!("Last-Event-ID: {}\r\n", cursor.0))
        .unwrap_or_default();
    let raw = format!(
        "GET {} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {AUTHORIZATION}\r\n{cursor}\r\n",
        CounterEvents::PATH,
    );
    let (status, headers, stream) = request(address, raw).await;
    assert_eq!(status, 200);
    assert!(
        headers
            .iter()
            .any(|header| header == "content-type: text/event-stream")
    );
    assert!(
        headers
            .iter()
            .any(|header| header == "transfer-encoding: chunked")
    );
    stream
}

async fn next_event(stream: &mut HttpSocket) -> (Cursor, Event) {
    let bytes = timeout(WAIT, chunk(stream))
        .await
        .expect("SSE event exceeded its deadline")
        .expect("SSE ended before its next event");
    let raw = std::str::from_utf8(&bytes).unwrap();
    let (cursor, data) = raw
        .strip_prefix("id: ")
        .unwrap()
        .split_once("\ndata: ")
        .unwrap();
    assert!(data.ends_with("\n\n"), "incomplete SSE event");
    (
        Cursor(cursor.parse().unwrap()),
        serde_json::from_str(data).unwrap(),
    )
}

type FixtureScope<B> =
    Scope<Arc<B>, Arc<B>, Arc<StaticMembership>, Arc<StaticMembership>, InlineWorkPool>;

fn fixture_scope<B: ChunkStore + RefStore>(
    backend: Arc<B>,
    scope: ScopeId,
    writer_seed: u8,
) -> FixtureScope<B> {
    let signer = SigningKey::from_bytes(&[writer_seed; 32]);
    let mut membership = StaticMembership::new();
    for seed in [1, 2, 3] {
        let admitted = SigningKey::from_bytes(&[seed; 32]);
        membership.set_permissions(
            scope,
            DeviceId(admitted.verifying_key().to_bytes()),
            [
                Permission::Read,
                Permission::Write,
                Permission::AcquireLease,
            ],
        );
    }
    membership.insert_scope_key(scope, 0, ScopeKey([33; 32]));
    let membership = Arc::new(membership);
    let access = EncryptedChunkAccess::new(
        Arc::clone(&backend),
        Arc::clone(&membership),
        CipherSuite::Aes256GcmSiv,
        Codec::None,
        Padding::None,
    );
    let reader = ScopeReader::new(
        access,
        Arc::clone(&backend),
        membership,
        ScopeConfig::new(scope),
        Arc::new(NodeCache::new(16 * 1024)),
    );
    Scope::new(reader, signer, InlineWorkPool)
}

fn bridge<B: ChunkStore + RefStore + Send + Sync + 'static>(
    backend: Arc<B>,
    writer_seed: u8,
    now: u64,
) -> Arc<dyn ObjectStore> {
    let store = SiphonObjectStore::spawn(
        ObjectStoreConfig {
            tenant: TENANT.to_owned(),
            lease_ms: NonZeroU64::new(100).unwrap(),
            queue_capacity: NonZeroUsize::new(8).unwrap(),
        },
        move |scope| Ok(fixture_scope(Arc::clone(&backend), scope, writer_seed)),
        move || now,
    )
    .unwrap();
    Arc::new(store)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn run_backend<B: ChunkStore + RefStore + Send + Sync + 'static>(open: impl Fn() -> Arc<B>) {
    let probe = Arc::new(EffectProbe::default());
    let watch_jobs = Arc::new(Mutex::new(Vec::new()));
    // Dropping the runtime stops its actor, server, SSE tasks and in-flight effect.
    // The MemStore survives as backing state, and PackStore is closed and reopened.
    runtime().block_on(async {
        let backend = open();
        let store = bridge(Arc::clone(&backend), 1, 1000);
        let address = start_server(Arc::clone(&store), backend, 1, &probe, &watch_jobs).await;
        let (denied, _) =
            post_json(address, CounterAction::PATH, json!(Command::Add(99)), None).await;
        assert_eq!(denied, 403);
        assert_eq!(action(address, Command::Add(3)).await, 3);
        let mut initial = subscribe(address, None).await;
        let (cursor, event) = next_event(&mut initial).await;
        assert_eq!((cursor, event), (Cursor(1), Event::Changed(3)));
        drop(initial);

        let (status, tools) = post_json(
            address,
            "/mcp",
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/list",
            }),
            Some(AUTHORIZATION),
        )
        .await;
        assert_eq!(status, 200);
        assert!(
            tools["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "api_counter")
        );
        let (status, called) = post_json(
            address,
            "/mcp",
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                    "name": "api_counter", "arguments": Command::Add(4),
                },
            }),
            Some(AUTHORIZATION),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(called["result"]["isError"], false, "{called}");
        assert_eq!(called["result"]["structuredContent"], 7, "{called}");

        let (status, _) = post_json(
            address,
            CounterAction::PATH,
            json!(Command::Fail),
            Some(AUTHORIZATION),
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(action(address, Command::Read).await, 7);
        action(
            address,
            Command::RunEffect {
                id: "echo".to_owned(),
                kind: "echo".to_owned(),
                payload: "ok".to_owned(),
            },
        )
        .await;
        let mut echoes = subscribe(address, Some(Cursor(2))).await;
        assert_eq!(
            next_event(&mut echoes).await,
            (Cursor(3), Event::Echoed(b"ok".to_vec()))
        );
        drop(echoes);

        action(
            address,
            Command::RunEffect {
                id: "crash".to_owned(),
                kind: "hold".to_owned(),
                payload: "pending".to_owned(),
            },
        )
        .await;
        timeout(WAIT, probe.waiting.notified())
            .await
            .expect("effect never started");
        let snapshot = store.load_snapshot(&object_id()).await.unwrap();
        assert_eq!(snapshot.last_cursor, Cursor(3));
        assert_eq!(snapshot.in_flight_effects.len(), 1);
        assert_eq!(
            snapshot.in_flight_effects[0].id,
            ObjectEffectId::new("crash")
        );
        assert_eq!(probe.starts.load(Ordering::SeqCst), 1);
        assert_eq!(probe.stops.load(Ordering::SeqCst), 0);
    });
    watch_jobs.lock().unwrap().clear();

    runtime().block_on(async {
        timeout(WAIT, probe.stopped.notified())
            .await
            .expect("runtime stopped without cancelling the effect");
        assert_eq!(probe.stops.load(Ordering::SeqCst), 1);
        let backend = open();
        let store = bridge(Arc::clone(&backend), 2, 2000);
        let address = start_server(Arc::clone(&store), backend, 2, &probe, &watch_jobs).await;
        let mut resumed = subscribe(address, Some(Cursor(1))).await;
        assert_eq!(
            next_event(&mut resumed).await,
            (Cursor(2), Event::Changed(7))
        );
        assert_eq!(
            next_event(&mut resumed).await,
            (Cursor(3), Event::Echoed(b"ok".to_vec()))
        );
        assert_eq!(
            next_event(&mut resumed).await,
            (Cursor(4), Event::Interrupted("crash".to_owned()))
        );
        assert_eq!(action(address, Command::Read).await, 7);
        assert_eq!(action(address, Command::Add(5)).await, 12);
        assert_eq!(
            next_event(&mut resumed).await,
            (Cursor(5), Event::Changed(12))
        );
        assert_eq!(
            probe.starts.load(Ordering::SeqCst),
            1,
            "recovery restarted an uncertain effect"
        );
    });
    watch_jobs.lock().unwrap().clear();

    runtime().block_on(async {
        let backend = open();
        let store = bridge(Arc::clone(&backend), 3, 3000);
        let address = start_server(Arc::clone(&store), backend, 3, &probe, &watch_jobs).await;
        assert_eq!(action(address, Command::Read).await, 12);
        let snapshot = store.load_snapshot(&object_id()).await.unwrap();
        assert_eq!(snapshot.last_cursor, Cursor(5));
        assert!(snapshot.in_flight_effects.is_empty());
        let history = store
            .read_events_since(&object_id(), Cursor::ZERO)
            .await
            .unwrap();
        let received: Vec<_> = history
            .iter()
            .map(|event| {
                (
                    event.cursor,
                    serde_json::from_slice::<Event>(&event.payload).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            received,
            [
                (Cursor(1), Event::Changed(3)),
                (Cursor(2), Event::Changed(7)),
                (Cursor(3), Event::Echoed(b"ok".to_vec())),
                (Cursor(4), Event::Interrupted("crash".to_owned())),
                (Cursor(5), Event::Changed(12)),
            ]
        );
        assert_eq!(probe.starts.load(Ordering::SeqCst), 1);
    });
    watch_jobs.lock().unwrap().clear();
}

#[test]
fn real_http_mcp_sse_and_interrupted_recovery_with_mem_store() {
    let backend = Arc::new(MemStore::new());
    run_backend(|| Arc::clone(&backend));
}

#[test]
fn real_http_mcp_sse_and_interrupted_recovery_with_pack_store() {
    let directory = tempfile::tempdir().unwrap();
    run_backend(|| Arc::new(PackStore::open(directory.path()).unwrap()));
}
