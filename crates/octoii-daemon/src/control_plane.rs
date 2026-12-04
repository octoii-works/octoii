//! Optional signed HTTP, resumable events, and MCP over native thread scopes.

use std::{convert::Infallible, io, net::SocketAddr, sync::Arc};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query as QueryParams, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use futures_util::stream;
use octoii_client::{LocalReader, ReadProfile};
use octoii_core::{agent::ThreadEvent, catalog::ThreadSummary, schema::decode};
use octoii_durable::{
    contract::{ActorKind, AuthContext, ContractError, Cursor, EventStream, Query, StreamFrame},
    server::{
        EventReceiver, EventSender, Router as DurableRouter, event_channel,
        mcp::{McpServerInfo, handle_mcp_request},
    },
};
use octoii_durable_bridge::{CapabilityBridge, CapabilityPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use siphon_durable::{Clock, EVENT_PREFIX, ReadScopeCx};
use siphon_store::{
    ChunkId, DeviceId, Permission, PersonalVerifier, RefStore, RefWatch, RequestContext,
    RequestReplayGuard, SignedRequest, VerifiedActor, WatchFilter,
};
use siphon_tokio::TokioClock;
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc, oneshot, watch},
    task::LocalSet,
};

use crate::{Error, LocalProfile, Result as DaemonResult};

const THREAD_READ: &str = "thread:read";
const READ_ACTION: u8 = 1;
const EVENT_BATCH: u64 = 64;
const MANIFEST_PATH: &str = "/.well-known/octoii-manifest.json";
const MCP_PATH: &str = "/mcp";
const LAST_EVENT_ID: &str = "last-event-id";
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const REQUEST_SKEW_MS: u64 = 30_000;
const REPLAY_CAPACITY: usize = 4096;

pub struct ControlPlaneService {
    listener: TcpListener,
    router: Router,
    reader: Arc<ReadProfile>,
    refs: RefWatch,
    reads: mpsc::Receiver<ProjectionRead>,
}

struct ControlPlane {
    reader: Arc<ReadProfile>,
    router: DurableRouter<ThreadProjection>,
    clock: TokioClock,
    replay: Mutex<RequestReplayGuard>,
    reads: mpsc::Sender<ProjectionRead>,
}

struct ThreadProjection {
    reader: Arc<ReadProfile>,
    thread: ThreadSummary,
    scope: LocalReader,
    roster: ChunkId,
    closing: watch::Receiver<()>,
    reads: mpsc::Sender<ProjectionRead>,
}

struct ProjectionRead {
    projection: Arc<ThreadProjection>,
    since: Cursor,
    reply: ProjectionReply,
}

enum ProjectionReply {
    Batch(oneshot::Sender<Result<EventBatch, ContractError>>),
    Stream(oneshot::Sender<Result<EventReceiver<ThreadEvent>, ContractError>>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadRoute {
    thread: String,
    #[serde(default)]
    since: Cursor,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThreadInput {}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EventsInput {
    #[serde(default)]
    since: Cursor,
}

#[derive(Deserialize, Serialize)]
struct EventBatch {
    events: Vec<StreamFrame<ThreadEvent>>,
    next_cursor: Cursor,
}

struct Thread;
struct Events;
struct ThreadEvents;

impl Query for Thread {
    const PATH: &str = "/api/thread";
    const DESCRIPTION: &str = "Read the selected Octoii thread.";
    const REQUIRED_SCOPES: &[&str] = &[THREAD_READ];
    type Input = ThreadInput;
    type Output = ThreadSummary;
}

impl Query for Events {
    const PATH: &str = "/api/thread-events";
    const DESCRIPTION: &str = "Read the next batch of durable events after a cursor.";
    const REQUIRED_SCOPES: &[&str] = &[THREAD_READ];
    type Input = EventsInput;
    type Output = EventBatch;

    fn input_schema() -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": { "since": { "type": "integer", "minimum": 0 } },
            "additionalProperties": false
        }))
    }
}

impl EventStream for ThreadEvents {
    const PATH: &str = "/api/thread-events/stream";
    const DESCRIPTION: &str = "Subscribe to durable events after a cursor.";
    const REQUIRED_SCOPES: &[&str] = &[THREAD_READ];
    type Params = ThreadInput;
    type Event = ThreadEvent;
}

impl ControlPlaneService {
    pub async fn bind(address: SocketAddr, profile: &LocalProfile) -> DaemonResult<Self> {
        if !address.ip().is_loopback() {
            return Err(Error::InvalidService(
                "the HTTP control plane requires a loopback address",
            ));
        }
        let listener = TcpListener::bind(address).await?;
        let refs = profile
            .catalog()
            .reader()
            .refs()
            .watch_refs(WatchFilter::All);
        let reader = Arc::new(ReadProfile::open(profile.directory()).await?);
        let (send, reads) = mpsc::channel(32);
        let router = Router::new()
            .route(MANIFEST_PATH, get(manifest))
            .route(Thread::PATH, get(dispatch))
            .route(Events::PATH, get(dispatch))
            .route(ThreadEvents::PATH, get(dispatch))
            .route(MCP_PATH, post(dispatch))
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
            .with_state(Arc::new(ControlPlane::new(Arc::clone(&reader), send)));
        Ok(Self {
            listener,
            router,
            reader,
            refs,
            reads,
        })
    }

    pub async fn serve(self) -> DaemonResult<()> {
        let Self {
            listener,
            router,
            reader,
            mut refs,
            reads,
        } = self;
        tracing::info!(address = %listener.local_addr()?, "control plane listening");
        // Siphon reads may be !Send. Keep projection and stream tasks local while
        // Axum's connection tasks exchange owned requests with this service.
        LocalSet::new()
            .run_until(async {
                tokio::select! {
                    result = axum::serve(listener, router) => Ok(result?),
                    () = project_reads(reads) => Err(Error::RuntimeStopped),
                    result = async {
                        while refs.recv().await.is_some() {
                            reader.refresh().await?;
                        }
                        Err(Error::Io(io::Error::other("control plane ref watch closed")))
                    } => result,
                }
            })
            .await
    }
}

impl ControlPlane {
    fn new(reader: Arc<ReadProfile>, reads: mpsc::Sender<ProjectionRead>) -> Self {
        let router = DurableRouter::<ThreadProjection>::new()
            .with_guard(Arc::new(CapabilityBridge::new(read_policy)))
            .query::<Thread, _, _>(|projection, _| async move { Ok(projection.thread.clone()) })
            .query::<Events, _, _>(|projection, input| {
                projection.read(input.since, ProjectionReply::Batch)
            })
            .stream::<ThreadEvents, _, _>(|projection, _, since| {
                projection.read(since, ProjectionReply::Stream)
            });
        Self {
            reader,
            router,
            clock: TokioClock::new(),
            replay: Mutex::new(RequestReplayGuard::new(REQUEST_SKEW_MS, REPLAY_CAPACITY)),
            reads,
        }
    }

    async fn authorize(
        &self,
        thread: &str,
        request: &SignedRequest,
        payload_digest: [u8; 32],
        closing: watch::Receiver<()>,
    ) -> Result<(Arc<ThreadProjection>, AuthContext), ContractError> {
        self.reader.refresh().await.map_err(storage)?;
        let denied = || ContractError::forbidden("thread read authorization was denied");
        let summary = self.reader.thread(thread).await.map_err(|error| {
            if matches!(error, octoii_client::Error::UnknownThread(_)) {
                denied()
            } else {
                storage(error)
            }
        })?;
        if summary.scope_id != request.scope_id {
            return Err(denied());
        }
        let scope = self.reader.scope(summary.scope_id).map_err(storage)?;
        let roster = self.reader.roster(summary.scope_id).map_err(storage)?;
        let roster_id = roster.id().map_err(storage)?;
        let authority = ed25519_dalek::VerifyingKey::from_bytes(&self.reader.authority_id().0)
            .map_err(storage)?;
        let mut verifier = PersonalVerifier::new(authority);
        // The local membership already verifies the chain from the profile authority.
        verifier
            .install_checkpoint(roster, roster_id)
            .map_err(storage)?;
        let expected = RequestContext {
            scope_id: summary.scope_id,
            required: Permission::Read,
            action: READ_ACTION,
            payload_digest,
        };
        let mut replay = self.replay.lock().await;
        let auth = CapabilityBridge::new(read_policy)
            .bind_request(
                &mut replay,
                &verifier,
                request,
                &expected,
                self.clock.now_ms(),
            )
            .map_err(|_| denied())?;
        drop(replay);
        let projection = Arc::new(ThreadProjection {
            reader: Arc::clone(&self.reader),
            thread: summary,
            scope,
            roster: roster_id,
            closing,
            reads: self.reads.clone(),
        });
        projection.check_roster()?;
        Ok((projection, auth))
    }
}

fn read_policy(_: VerifiedActor) -> Option<CapabilityPolicy> {
    Some(CapabilityPolicy::new(
        ActorKind::Agent,
        vec![THREAD_READ.into()],
    ))
}

impl ThreadProjection {
    async fn read<T>(
        self: Arc<Self>,
        since: Cursor,
        reply: impl FnOnce(oneshot::Sender<Result<T, ContractError>>) -> ProjectionReply,
    ) -> Result<T, ContractError> {
        let (sender, result) = oneshot::channel();
        let reads = self.reads.clone();
        let request = ProjectionRead {
            projection: self,
            since,
            reply: reply(sender),
        };
        reads
            .send(request)
            .await
            .map_err(|_| storage("control plane projection stopped"))?;
        result.await.map_err(storage)?
    }

    fn check_roster(&self) -> Result<(), ContractError> {
        let current = self.reader.roster(self.thread.scope_id).map_err(storage)?;
        if current.id().map_err(storage)? != self.roster {
            return Err(ContractError::forbidden("thread membership changed"));
        }
        Ok(())
    }

    async fn events(&self, since: Cursor) -> Result<EventBatch, ContractError> {
        self.check_roster()?;
        let snapshot = self.scope.snapshot().await.map_err(storage)?;
        let read = ReadScopeCx::at(&self.scope, &snapshot);
        let latest = read.event_cursor().await.map_err(storage)?;
        if since.0 > latest {
            return Err(ContractError::bad_request("cursor is past the thread head"));
        }
        let next_cursor = Cursor(since.0.saturating_add(EVENT_BATCH).min(latest));
        let rows = if since < next_cursor {
            read.read_events_range(since.next().0..=next_cursor.0)
                .await
                .map_err(storage)?
        } else {
            Vec::new()
        };
        self.check_roster()?;
        let events = rows
            .into_iter()
            .map(|(seq, value)| {
                Ok(StreamFrame {
                    cursor: Cursor(seq),
                    event: decode(&value).map_err(storage)?,
                })
            })
            .collect::<Result<_, ContractError>>()?;
        Ok(EventBatch {
            events,
            next_cursor,
        })
    }
}

async fn project_reads(mut reads: mpsc::Receiver<ProjectionRead>) {
    while let Some(ProjectionRead {
        projection,
        since,
        reply,
    }) = reads.recv().await
    {
        match reply {
            ProjectionReply::Batch(reply) if !reply.is_closed() => {
                let _ = reply.send(projection.events(since).await);
            }
            ProjectionReply::Stream(reply) if !reply.is_closed() => {
                let _ = reply.send(subscribe(projection, since).await);
            }
            _ => {}
        }
    }
}

async fn subscribe(
    projection: Arc<ThreadProjection>,
    since: Cursor,
) -> Result<EventReceiver<ThreadEvent>, ContractError> {
    let first = projection.events(since).await?;
    let (sender, receiver) = event_channel(1);
    tokio::task::spawn_local(async move {
        let mut closing = projection.closing.clone();
        tokio::select! {
            _ = closing.changed() => {}
            result = publish_events(&projection, first, &sender) => {
                if let Err(error) = result {
                    tracing::debug!(%error, "control plane event stream closed");
                }
            }
        }
    });
    Ok(receiver)
}

async fn publish_events(
    projection: &ThreadProjection,
    mut batch: EventBatch,
    sender: &EventSender<ThreadEvent>,
) -> Result<(), ContractError> {
    let mut changes = projection
        .scope
        .watch_prefix(EVENT_PREFIX)
        .await
        .map_err(storage)?;
    loop {
        let since = batch.next_cursor;
        for frame in batch.events {
            projection.check_roster()?;
            sender.send(frame).await?;
        }
        // Re-read after registering the watch to cover commits during setup.
        batch = projection.events(since).await?;
        if batch.next_cursor == since && changes.recv().await.map_err(storage)?.is_none() {
            return Ok(());
        }
    }
}

async fn manifest(State(control): State<Arc<ControlPlane>>) -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(control.router.manifest()),
    )
        .into_response()
}

async fn dispatch(
    State(control): State<Arc<ControlPlane>>,
    QueryParams(route): QueryParams<ThreadRoute>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match dispatch_signed(&control, route, method, uri, headers, body).await {
        Ok(response) => response,
        Err(error) => (
            StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            [(header::CACHE_CONTROL, "no-store")],
            Json(error),
        )
            .into_response(),
    }
}

async fn dispatch_signed(
    control: &ControlPlane,
    route: ThreadRoute,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ContractError> {
    let request = signed_request(&headers)?;
    let last_event_id = headers.get(LAST_EVENT_ID);
    let target = uri.path_and_query().map_or(uri.path(), |p| p.as_str());
    let digest = payload_digest(
        control.reader.device_id(),
        &method,
        target,
        last_event_id.map_or(&[], |value| value.as_bytes()),
        &body,
    );
    let (close, closing) = watch::channel(());
    let (projection, auth) = control
        .authorize(&route.thread, &request, digest, closing)
        .await?;
    let router = &control.router;
    let path = uri.path();
    let value = match path {
        Thread::PATH => {
            router
                .dispatch_raw_query(projection, path, json!({}), &auth)
                .await?
        }
        Events::PATH => {
            router
                .dispatch_raw_query(projection, path, json!({"since": route.since}), &auth)
                .await?
        }
        ThreadEvents::PATH => {
            let since = match last_event_id {
                Some(value) => value
                    .to_str()
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .map(Cursor)
                    .ok_or_else(|| ContractError::bad_request("invalid Last-Event-ID"))?,
                None => route.since,
            };
            let receiver = router
                .dispatch_raw_stream(projection, path, json!({}), since, &auth)
                .await?;
            let frames = stream::unfold((receiver, close), |(mut receiver, close)| async {
                let frame = receiver.recv().await?;
                let event = Event::default()
                    .id(frame.cursor.0.to_string())
                    .data(frame.event.to_string());
                Some((Ok::<_, Infallible>(event), (receiver, close)))
            });
            let events = Sse::new(frames).keep_alive(KeepAlive::default());
            return Ok(([(header::CACHE_CONTROL, "no-store")], events).into_response());
        }
        MCP_PATH => {
            let payload = serde_json::from_slice(&body)
                .map_err(|_| ContractError::bad_request("invalid JSON-RPC body"))?;
            let info = McpServerInfo {
                name: "octoii".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            };
            handle_mcp_request(router, projection, payload, &auth, &info).await
        }
        _ => return Err(ContractError::not_found("unknown control plane route")),
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response())
}

fn signed_request(headers: &HeaderMap) -> Result<SignedRequest, ContractError> {
    let unauthorized = || ContractError::unauthorized("a Siphon signed request is required");
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.as_bytes().strip_prefix(b"Siphon "))
        .ok_or_else(unauthorized)?;
    let wire = hex::decode(raw).map_err(|_| unauthorized())?;
    SignedRequest::decode(&wire).map_err(|_| unauthorized())
}

fn payload_digest(
    audience: DeviceId,
    method: &Method,
    target: &str,
    last_event_id: &[u8],
    body: &[u8],
) -> [u8; 32] {
    let mut hash = blake3::Hasher::new_derive_key("octoii/v1/control-plane");
    for field in [
        &audience.0,
        method.as_str().as_bytes(),
        target.as_bytes(),
        last_event_id,
        body,
    ] {
        hash.update(&(field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    *hash.finalize().as_bytes()
}

fn storage(error: impl std::fmt::Display) -> ContractError {
    tracing::warn!(%error, "control plane could not read the local profile");
    ContractError::internal("thread projection unavailable")
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU64, time::Duration};

    use octoii_client::{NewThread, profile::Identity};
    use octoii_core::{permissions::Mode, schema::encode};
    use siphon_durable::{TurnCommit, claim_and_commit_turn, commit_turn};
    use siphon_store::DeviceRoster;

    use super::*;

    fn authorization(
        identity: &Identity,
        roster: &DeviceRoster,
        method: Method,
        target: &str,
        last_event_id: &[u8],
        body: &[u8],
    ) -> String {
        let mut request = SignedRequest {
            version: SignedRequest::VERSION,
            scope_id: roster.scope_id,
            key_epoch: roster.key_epoch,
            auth_ref: Some(roster.id().unwrap()),
            action: READ_ACTION,
            timestamp_ms: TokioClock::new().now_ms(),
            nonce: rand::random(),
            payload_digest: payload_digest(identity.id(), &method, target, last_event_id, body),
            writer: identity.id(),
            signature: [0; 64],
        };
        request.sign(&identity.signer).unwrap();
        format!("Siphon {}", hex::encode(request.encode().unwrap()))
    }

    #[tokio::test]
    async fn signed_http_mcp_and_sse_share_native_thread_cursors() {
        LocalSet::new().run_until(exercise_control_plane()).await;
    }

    async fn exercise_control_plane() {
        let temp = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(temp.path()).await.unwrap();
        let identity = Identity::load(temp.path()).unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Durable projection".into(),
                model: "test/model".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let other = profile
            .create_thread(NewThread {
                title: "Different scope".into(),
                model: "test/model".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let roster = profile.roster(thread.scope_id).unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let event = |summary: &str| {
            encode(&ThreadEvent::TurnFailed {
                summary: summary.into(),
            })
            .unwrap()
        };
        let first = claim_and_commit_turn(
            &scope,
            scope.begin().await.unwrap(),
            profile.clock().now_ms(),
            NonZeroU64::new(60_000).unwrap(),
            TurnCommit {
                event_appends: (0..EVENT_BATCH)
                    .map(|_| event("history"))
                    .chain([event("first"), event("second")])
                    .collect(),
                ..TurnCommit::default()
            },
        )
        .await
        .unwrap();
        let service = ControlPlaneService::bind("127.0.0.1:0".parse().unwrap(), &profile)
            .await
            .unwrap();
        let base = format!("http://{}", service.listener.local_addr().unwrap());
        let task = tokio::task::spawn_local(service.serve());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        let metadata = format!("{}?thread={}", Thread::PATH, thread.id);
        let auth = authorization(&identity, &roster, Method::GET, &metadata, b"", b"");
        let request = || client.get(format!("{base}{metadata}"));
        assert_eq!(
            request().send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let foreign = format!("{}?thread={}", Thread::PATH, other.id);
        let foreign_auth = authorization(&identity, &roster, Method::GET, &foreign, b"", b"");
        assert_eq!(
            client
                .get(format!("{base}{foreign}"))
                .header(header::AUTHORIZATION, foreign_auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let events = format!("{}?thread={}&since=65", Events::PATH, thread.id);
        assert_eq!(
            client
                .get(format!("{base}{events}"))
                .header(header::AUTHORIZATION, &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let read: ThreadSummary = request()
            .header(header::AUTHORIZATION, &auth)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(read, thread);
        assert_eq!(
            request()
                .header(header::AUTHORIZATION, &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        let auth = authorization(&identity, &roster, Method::GET, &events, b"", b"");
        let batch: EventBatch = client
            .get(format!("{base}{events}"))
            .header(header::AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(batch.next_cursor, Cursor(66));
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].cursor, Cursor(66));
        assert!(matches!(
            &batch.events[0].event,
            ThreadEvent::TurnFailed { summary } if summary == "second"
        ));

        let first_page = format!("{}?thread={}", Events::PATH, thread.id);
        let auth = authorization(&identity, &roster, Method::GET, &first_page, b"", b"");
        let page: EventBatch = client
            .get(format!("{base}{first_page}"))
            .header(header::AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page.events.len(), EVENT_BATCH as usize);
        assert_eq!(page.next_cursor, Cursor(EVENT_BATCH));

        let mcp = format!("{MCP_PATH}?thread={}", thread.id);
        let bus = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": Events::PATH, "arguments": { "since": 65 } }
        })
        .to_string();
        let auth = authorization(&identity, &roster, Method::POST, &mcp, b"", bus.as_bytes());
        let request = || {
            client
                .post(format!("{base}{mcp}"))
                .header(header::AUTHORIZATION, &auth)
        };
        assert_eq!(
            request().body("{}").send().await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let read: Value = request()
            .body(bus)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            read["result"]["structuredContent"],
            serde_json::to_value(batch).unwrap()
        );

        let stream = format!("{}?thread={}&since=0", ThreadEvents::PATH, thread.id);
        let auth = authorization(&identity, &roster, Method::GET, &stream, b"65", b"");
        let request = || {
            client
                .get(format!("{base}{stream}"))
                .header(header::AUTHORIZATION, &auth)
        };
        assert_eq!(
            request()
                .header(LAST_EVENT_ID, "0")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let mut response = request()
            .header(LAST_EVENT_ID, "65")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let mut result = String::new();
        while !result.contains("id: 66\n") {
            result
                .push_str(std::str::from_utf8(&response.chunk().await.unwrap().unwrap()).unwrap());
        }
        commit_turn(
            &scope,
            scope.begin().await.unwrap(),
            first.epoch,
            profile.clock().now_ms(),
            TurnCommit {
                event_appends: vec![event("third")],
                ..TurnCommit::default()
            },
        )
        .await
        .unwrap();
        while !result.contains("id: 67\n") {
            result
                .push_str(std::str::from_utf8(&response.chunk().await.unwrap().unwrap()).unwrap());
        }
        assert!(result.contains("second"));
        assert!(!result.contains("id: 65\n"));
        task.abort();
    }
}
