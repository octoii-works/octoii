use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    routing::post,
};
use octoii_core::{
    agent::{AgentState, WATCH_TOPIC, WatchTrigger, WatchWake},
    schema::{STATE, decode, encode},
};
use serde_json::Value;
use siphon_durable::{RoutedSignal, SignalId};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
};

use crate::{Error, LocalProfile, Result};

const REQUEST_LIMIT: usize = 64 * 1024;
const ACK_TIMEOUT: Duration = Duration::from_secs(15);

pub struct WebhookService {
    listener: TcpListener,
    router: Router,
}

#[derive(Clone)]
struct WebhookState {
    token: blake3::Hash,
    sender: mpsc::Sender<WebhookRequest>,
}

pub struct WebhookInbox(mpsc::Receiver<WebhookRequest>);

pub(crate) struct WebhookRequest {
    pub(crate) event: Value,
    pub(crate) accepted: oneshot::Sender<bool>,
}

impl WebhookService {
    pub async fn bind(address: SocketAddr, profile: &LocalProfile) -> Result<(Self, WebhookInbox)> {
        if !address.ip().is_loopback() {
            return Err(Error::InvalidService(
                "webhook ingress requires a loopback address",
            ));
        }
        let secret = profile
            .secret("webhook")
            .await?
            .filter(|record| record.value.with(|value| value.len() >= 32))
            .ok_or(Error::InvalidService(
                "set the webhook secret to at least 32 bytes",
            ))?;
        let listener = TcpListener::bind(address).await?;
        let (sender, receiver) = mpsc::channel(16);
        let state = WebhookState {
            token: secret.value.with(|value| blake3::hash(value.as_bytes())),
            sender,
        };
        let router = Router::new()
            .route("/webhook", post(ingest))
            .layer(DefaultBodyLimit::max(REQUEST_LIMIT))
            .with_state(state);
        Ok((Self { listener, router }, WebhookInbox(receiver)))
    }

    pub async fn serve(self) -> Result<()> {
        Ok(axum::serve(self.listener, self.router).await?)
    }
}

pub(crate) async fn next(inbox: &mut Option<WebhookInbox>) -> Option<WebhookRequest> {
    match inbox {
        Some(WebhookInbox(receiver)) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn ingest(State(state): State<WebhookState>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let Some(token) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "))
    else {
        return StatusCode::UNAUTHORIZED;
    };
    if blake3::hash(token) != state.token {
        return StatusCode::UNAUTHORIZED;
    }
    let Ok(event @ Value::Object(_)) = serde_json::from_slice(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let (accepted, response) = oneshot::channel();
    if state
        .sender
        .try_send(WebhookRequest { event, accepted })
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    match tokio::time::timeout(ACK_TIMEOUT, response).await {
        Ok(Ok(true)) => StatusCode::NO_CONTENT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

pub(crate) async fn matched_signals(
    profile: &LocalProfile,
    event: Value,
) -> Result<Vec<RoutedSignal>> {
    let mut signals = Vec::new();
    let delivery: [u8; 16] = rand::random();
    for thread in profile
        .threads()
        .await?
        .into_iter()
        .filter(|thread| !thread.archived)
    {
        let scope = profile.scope(thread.scope_id)?;
        let snapshot = scope.reader().snapshot().await?;
        let Some(value) = scope.reader().get(&snapshot, STATE).await? else {
            continue;
        };
        let state: AgentState = decode(value.as_ref())?;
        for (id, watch) in state.active_watches {
            if !watch.is_armed() {
                continue;
            }
            let WatchTrigger::External { filter } = watch.trigger else {
                continue;
            };
            if filter["type"] != "webhook" || !matches_filter(&filter["filter"], &event) {
                continue;
            }
            let hash = if watch.automation.is_some() {
                blake3::derive_key(
                    "octoii/v1/webhook-delivery",
                    &[delivery.as_slice(), id.as_bytes()].concat(),
                )
            } else {
                blake3::derive_key("octoii/v1/webhook-wake", id.as_bytes())
            };
            signals.push(RoutedSignal {
                id: SignalId(*hash.first_chunk().expect("signal ID fits in BLAKE3 hash")),
                target: scope.id(),
                topic: Bytes::from_static(WATCH_TOPIC),
                payload: encode(&WatchWake {
                    id,
                    payload: event.clone(),
                })?,
            });
        }
    }
    Ok(signals)
}

fn matches_filter(filter: &Value, event: &Value) -> bool {
    match (filter, event) {
        (Value::Object(expected), Value::Object(actual)) => expected.iter().all(|(key, value)| {
            actual
                .get(key)
                .is_some_and(|candidate| matches_filter(value, candidate))
        }),
        (expected, actual) => expected == actual,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_filters_distinguish_missing_and_explicit_null() {
        let filter = json!({"event":"released","package":{"name":"octoii","tag":null}});
        assert!(matches_filter(
            &filter,
            &json!({
                "event":"released","package":{"name":"octoii","tag":null,"owner":"dev"}
            })
        ));
        assert!(!matches_filter(
            &filter,
            &json!({"event":"released","package":{"name":"octoii"}})
        ));
    }

    #[tokio::test]
    async fn ingress_requires_authentication_and_durable_acknowledgement() {
        let (sender, mut receiver) = mpsc::channel(1);
        let secret = "webhook-test-credential-with-32-bytes";
        let state = WebhookState {
            token: blake3::hash(secret.as_bytes()),
            sender,
        };
        assert_eq!(
            ingest(
                State(state.clone()),
                HeaderMap::new(),
                Bytes::from_static(b"{}")
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        assert!(receiver.try_recv().is_err());
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, format!("Bearer {secret}").parse().unwrap());
        let ingress = tokio::spawn(ingest(
            State(state),
            headers,
            Bytes::from_static(br#"{"event":"released"}"#),
        ));
        let request = receiver.recv().await.unwrap();
        assert!(!ingress.is_finished());
        assert_eq!(request.event, json!({"event":"released"}));
        request.accepted.send(true).unwrap();
        assert_eq!(ingress.await.unwrap(), StatusCode::NO_CONTENT);
    }
}
