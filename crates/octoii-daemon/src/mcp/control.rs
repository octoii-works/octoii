//! Bounded, full-duplex control for one inherited sidecar connection.

use std::{
    collections::BTreeMap,
    io,
    os::unix::net::UnixStream as StdStream,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use octoii_protocol::rpc::{SidecarOperation, SidecarPayload};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::{json, value::RawValue};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{OnceCell, OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
    time::timeout,
};
use zeroize::Zeroizing;

use super::{McpError, Result};

const MAX_FRAME: usize = 4 * 1024 * 1024;
const MAX_PENDING: usize = 16;
const DEADLINE: Duration = Duration::from_secs(5);

struct Replies {
    next_id: u64,
    waiting: BTreeMap<u64, oneshot::Sender<Result<SidecarPayload>>>,
}

struct Pending {
    id: u64,
    replies: Arc<Mutex<Replies>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.replies
            .lock()
            .expect("sidecar replies")
            .waiting
            .remove(&self.id);
    }
}

#[derive(Clone)]
enum Event {
    Frame(Arc<str>),
    End,
}

#[derive(Clone)]
struct Events {
    screen: broadcast::Sender<Event>,
    audit: broadcast::Sender<Event>,
}

pub(super) struct Control {
    outgoing: mpsc::Sender<Zeroizing<Vec<u8>>>,
    replies: Arc<Mutex<Replies>>,
    events: Events,
    screen: Arc<Semaphore>,
    audit_started: OnceCell<()>,
    closed: watch::Receiver<()>,
    worker: JoinHandle<()>,
}

pub(crate) struct ControlEvents {
    feed: broadcast::Receiver<Event>,
    cancelled: watch::Receiver<bool>,
    closed: watch::Receiver<()>,
    screen_stop: Option<ScreenStop>,
}

struct ScreenStop {
    control: Weak<Control>,
    stop: Option<(OwnedSemaphorePermit, SidecarPayload)>,
}

impl Drop for ScreenStop {
    fn drop(&mut self) {
        if let (Some(control), Some((permit, params))) = (self.control.upgrade(), self.stop.take())
        {
            tokio::spawn(async move {
                // A failed stop leaves the old stream's identity uncertain.
                let _permit = permit;
                if !matches!(
                    control.request("screencast_stop", Some(&params.0)).await,
                    Ok(_) | Err(McpError::Rejected)
                ) {
                    control.close();
                }
            });
        }
    }
}

impl ControlEvents {
    pub(crate) async fn next(&mut self) -> Result<Option<String>> {
        loop {
            tokio::select! {
                biased;
                _ = self.cancelled.wait_for(|closed| *closed) => return Ok(None),
                _ = self.closed.changed() => return Ok(None),
                event = self.feed.recv() => match event {
                    Ok(Event::Frame(frame)) => return Ok(Some(frame.to_string())),
                    Ok(Event::End) => {
                        if let Some(stop) = &mut self.screen_stop { stop.stop = None; }
                        return Ok(None);
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(None),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                },
            }
        }
    }
}

impl Control {
    pub(super) fn new(stream: StdStream) -> Result<Arc<Self>> {
        stream
            .set_nonblocking(true)
            .map_err(|_| McpError::Transport)?;
        let stream = UnixStream::from_std(stream).map_err(|_| McpError::Transport)?;
        let (reader, writer) = stream.into_split();
        let (outgoing, incoming) = mpsc::channel(MAX_PENDING);
        let (live, closed) = watch::channel(());
        let replies = Arc::new(Mutex::new(Replies {
            next_id: 1,
            waiting: BTreeMap::new(),
        }));
        let events = Events {
            screen: broadcast::channel(2).0,
            audit: broadcast::channel(32).0,
        };
        let worker = tokio::spawn({
            let replies = replies.clone();
            let events = events.clone();
            async move {
                let _live = live;
                let result = tokio::select! {
                    result = read_replies(reader, &replies, &events) => result,
                    result = write_requests(writer, incoming) => result,
                };
                if let Err(error) = result {
                    tracing::debug!(%error, "managed MCP control connection ended");
                }
            }
        });
        Ok(Arc::new(Self {
            outgoing,
            replies,
            events,
            screen: Arc::new(Semaphore::new(1)),
            audit_started: OnceCell::new(),
            closed,
            worker,
        }))
    }

    pub(super) fn close(&self) {
        self.worker.abort();
    }

    pub(super) async fn human_request(
        self: &Arc<Self>,
        mut cancelled: watch::Receiver<bool>,
        operation: SidecarOperation,
        params: &str,
    ) -> Result<(SidecarPayload, Option<ControlEvents>)> {
        if *cancelled.borrow() {
            return Err(McpError::Invalidated);
        }
        if params.len() > MAX_FRAME {
            return Err(McpError::Limit);
        }
        match operation {
            SidecarOperation::ScreencastStart => {
                let permit = self
                    .screen
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| McpError::Busy)?;
                let stop = screen_stop(params)?;
                let mut events = self.events(&self.events.screen, cancelled);
                let control = self.clone();
                let params = SidecarPayload(params.to_owned());
                // Finish admission even if the RPC disconnects. Dropping the
                // result then stops the upstream screencast.
                let started = tokio::spawn(async move {
                    let reply = control
                        .subscribe("screencast_start", Some(&params.0))
                        .await?;
                    events.screen_stop = Some(ScreenStop {
                        control: Arc::downgrade(&control),
                        stop: Some((permit, stop)),
                    });
                    Ok((reply, Some(events)))
                });
                started.await.map_err(|_| McpError::Transport)?
            }
            SidecarOperation::SubscribeAudit => {
                if !params.is_empty() {
                    return Err(McpError::InvalidTool);
                }
                let events = self.events(&self.events.audit, cancelled);
                let control = self.clone();
                // The wire has no unsubscribe or subscription IDs. Fan out one
                // upstream audit subscription for the life of the seat.
                let started = tokio::spawn(async move {
                    control
                        .audit_started
                        .get_or_try_init(|| async {
                            control.subscribe("subscribe_audit", None).await.map(drop)
                        })
                        .await
                        .map(|_| ())
                });
                started.await.map_err(|_| McpError::Transport)??;
                Ok((
                    SidecarPayload(r#"{"subscribed":true}"#.into()),
                    Some(events),
                ))
            }
            operation => {
                let method = match operation {
                    SidecarOperation::InspectForms => "inspect_forms",
                    SidecarOperation::SecretFill => {
                        validate_fill(params)?;
                        "secret_fill"
                    }
                    SidecarOperation::ScreencastInput => "screencast_input",
                    SidecarOperation::ScreencastStop => "screencast_stop",
                    SidecarOperation::PasskeyRegister => "passkey_register",
                    SidecarOperation::PasskeyAssert => "passkey_assert",
                    SidecarOperation::ScreencastStart | SidecarOperation::SubscribeAudit => {
                        unreachable!()
                    }
                };
                let reply = tokio::select! {
                    biased;
                    _ = cancelled.wait_for(|closed| *closed) => return Err(McpError::Invalidated),
                    result = self.request(method, Some(params)) => result?,
                };
                if operation == SidecarOperation::ScreencastStop {
                    let _ = self.events.screen.send(Event::End);
                }
                Ok((reply, None))
            }
        }
    }

    pub(super) async fn close_session_tabs(&self, owner: &str) -> Result<()> {
        #[derive(Deserialize)]
        struct Closed {
            #[serde(rename = "closed")]
            _count: u64,
        }
        let params = json!({"owner_session": owner}).to_string();
        let response = self.request("close_session_tabs", Some(&params)).await?;
        serde_json::from_str::<Closed>(&response.0)
            .map(drop)
            .map_err(|_| McpError::Protocol)
    }

    fn events(
        &self,
        sender: &broadcast::Sender<Event>,
        cancelled: watch::Receiver<bool>,
    ) -> ControlEvents {
        ControlEvents {
            feed: sender.subscribe(),
            cancelled,
            closed: self.closed.clone(),
            screen_stop: None,
        }
    }

    async fn subscribe(&self, method: &str, params: Option<&str>) -> Result<SidecarPayload> {
        let reply = match self.request(method, params).await {
            Ok(reply) => reply,
            Err(error) => {
                if error == McpError::Timeout {
                    self.close();
                }
                return Err(error);
            }
        };
        #[derive(Deserialize)]
        struct Subscription {
            subscribed: bool,
        }
        if !serde_json::from_str::<Subscription>(&reply.0).is_ok_and(|reply| reply.subscribed) {
            self.close();
            return Err(McpError::Protocol);
        }
        Ok(reply)
    }

    async fn request(&self, method: &str, params: Option<&str>) -> Result<SidecarPayload> {
        let (reply, response) = oneshot::channel();
        let pending = {
            let mut replies = self.replies.lock().expect("sidecar replies");
            if replies.waiting.len() >= MAX_PENDING {
                return Err(McpError::Busy);
            }
            let id = replies.next_id;
            replies.next_id = id.checked_add(1).ok_or(McpError::Limit)?;
            replies.waiting.insert(id, reply);
            Pending {
                id,
                replies: self.replies.clone(),
            }
        };
        let frame = request_frame(pending.id, method, params)?;
        self.outgoing.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => McpError::Busy,
            mpsc::error::TrySendError::Closed(_) => McpError::Transport,
        })?;
        let mut closed = self.closed.clone();
        timeout(DEADLINE, async {
            tokio::select! {
                biased;
                reply = response => reply.map_err(|_| McpError::Transport)?,
                _ = closed.changed() => Err(McpError::Transport),
            }
        })
        .await
        .map_err(|_| McpError::Timeout)?
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.close();
    }
}

fn request_frame(id: u64, method: &str, params: Option<&str>) -> Result<Zeroizing<Vec<u8>>> {
    let prefix = format!(r#"{{"type":"control","id":{id},"request":{{"method":"{method}""#);
    let field = b",\"params\":";
    let size = prefix.len() + params.map_or(0, |params| field.len() + params.len()) + 2;
    if size > MAX_FRAME {
        return Err(McpError::Limit);
    }
    if let Some(params) = params
        && (!params.trim_start().starts_with('{')
            || serde_json::from_str::<IgnoredAny>(params).is_err())
    {
        return Err(McpError::InvalidTool);
    }
    // Allocate the complete frame before copying any sensitive bytes.
    let mut frame = Zeroizing::new(Vec::with_capacity(size + 4));
    frame.extend_from_slice(&(size as u32).to_le_bytes());
    frame.extend_from_slice(prefix.as_bytes());
    if let Some(params) = params {
        frame.extend_from_slice(field);
        frame.extend_from_slice(params.as_bytes());
    }
    frame.extend_from_slice(b"}}");
    Ok(frame)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Incoming<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    id: Option<u64>,
    ok: Option<bool>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    event: Option<&'a str>,
    #[serde(rename = "error")]
    _error: Option<IgnoredAny>,
    audit: Option<IgnoredAny>,
    frame: Option<IgnoredAny>,
}

async fn read_replies(
    mut reader: OwnedReadHalf,
    replies: &Mutex<Replies>,
    events: &Events,
) -> Result<()> {
    loop {
        let size = match reader.read_u32_le().await {
            Ok(size) => size as usize,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(_) => return Err(McpError::Transport),
        };
        if !(1..=MAX_FRAME).contains(&size) {
            return Err(McpError::Limit);
        }
        let mut bytes = Zeroizing::new(vec![0; size]);
        reader
            .read_exact(&mut bytes)
            .await
            .map_err(|_| McpError::Transport)?;
        let frame: Incoming<'_> = serde_json::from_slice(&bytes).map_err(|_| McpError::Protocol)?;
        match (frame.kind, frame.id, frame.ok, frame.event) {
            (Some("control_reply"), Some(id), Some(ok), None) => {
                if let Some(reply) = replies.lock().expect("sidecar replies").waiting.remove(&id) {
                    // Passkey material never visits a serde_json Value.
                    let result = if ok {
                        Ok(SidecarPayload(
                            frame.result.map_or("null", RawValue::get).to_owned(),
                        ))
                    } else {
                        Err(McpError::Rejected)
                    };
                    let _ = reply.send(result);
                }
            }
            (None, None, None, Some(event)) if frame.result.is_none() => {
                let sender = match event {
                    "screencast_frame" if frame.frame.is_some() && frame.audit.is_none() => {
                        &events.screen
                    }
                    "audit" if frame.audit.is_some() && frame.frame.is_none() => &events.audit,
                    _ => return Err(McpError::Protocol),
                };
                if sender.receiver_count() != 0 {
                    let text = std::str::from_utf8(&bytes).map_err(|_| McpError::Protocol)?;
                    let _ = sender.send(Event::Frame(Arc::from(text)));
                }
            }
            _ => return Err(McpError::Protocol),
        }
    }
}

async fn write_requests(
    mut writer: OwnedWriteHalf,
    mut incoming: mpsc::Receiver<Zeroizing<Vec<u8>>>,
) -> Result<()> {
    while let Some(frame) = incoming.recv().await {
        writer
            .write_all(&frame)
            .await
            .map_err(|_| McpError::Transport)?;
    }
    Ok(())
}

fn screen_stop(params: &str) -> Result<SidecarPayload> {
    #[derive(Deserialize, Serialize)]
    struct Target<'a> {
        #[serde(borrow)]
        handle: &'a RawValue,
        #[serde(borrow)]
        handoff_id: &'a RawValue,
    }
    let target: Target<'_> = serde_json::from_str(params).map_err(|_| McpError::InvalidTool)?;
    Ok(SidecarPayload(
        serde_json::to_string(&target).map_err(|_| McpError::InvalidTool)?,
    ))
}

fn validate_fill(params: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Request<'a> {
        #[serde(borrow)]
        operation: &'a RawValue,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Operation<'a> {
        kind: &'a str,
        #[serde(borrow)]
        fields: Option<Vec<&'a RawValue>>,
        #[serde(borrow)]
        submit_ref_id: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Field<'a> {
        kind: &'a str,
        #[serde(borrow)]
        ref_id: &'a RawValue,
        #[serde(borrow)]
        value: Option<&'a RawValue>,
        #[serde(borrow)]
        values: Option<Vec<&'a RawValue>>,
        clear_first: Option<bool>,
    }
    let invalid = |_| McpError::InvalidTool;
    if params.len() > MAX_FRAME {
        return Err(McpError::Limit);
    }
    let request: Request<'_> = serde_json::from_str(params).map_err(invalid)?;
    let operation: Operation<'_> =
        serde_json::from_str(request.operation.get()).map_err(invalid)?;
    let string = |value: &RawValue| value.get().starts_with('"');
    let submit_is_string = operation.submit_ref_id.is_some_and(string);
    match (operation.kind, operation.fields) {
        ("submit_autofilled", None) if submit_is_string => Ok(()),
        ("inject_and_submit", Some(fields))
            if operation.submit_ref_id.is_none() || submit_is_string =>
        {
            for value in fields {
                let field: Field<'_> = serde_json::from_str(value.get()).map_err(invalid)?;
                let valid = match field.kind {
                    "text" => field.value.is_some_and(string) && field.values.is_none(),
                    "select" => {
                        field
                            .values
                            .is_some_and(|values| values.into_iter().all(string))
                            && field.value.is_none()
                            && field.clear_first.is_none()
                    }
                    _ => false,
                };
                if !valid || !string(field.ref_id) {
                    return Err(McpError::InvalidTool);
                }
            }
            Ok(())
        }
        _ => Err(McpError::InvalidTool),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_validates_tagged_fields_without_decoding_values() {
        for operation in [
            r#"{"kind":"inject_and_submit","fields":[{"kind":"text","ref_id":"e1-2","value":"synthetic\"value"},{"kind":"select","ref_id":"e1-3","values":["synthetic-option"]}]}"#,
            r#"{"kind":"submit_autofilled","submit_ref_id":"e1-4"}"#,
        ] {
            assert!(validate_fill(&format!(r#"{{"operation":{operation}}}"#)).is_ok());
        }
        for operation in [
            r#"{"kind":"inject_and_submit","fields":[{"ref_id":"e1-2","value":"untagged"}]}"#,
            r#"{"kind":"inject_and_submit","fields":[{"kind":"select","ref_id":"e1-3","values":[42]}]}"#,
            r#"{"kind":"submit_autofilled","fields":[],"submit_ref_id":"e1-4"}"#,
        ] {
            assert_eq!(
                validate_fill(&format!(r#"{{"operation":{operation}}}"#)),
                Err(McpError::InvalidTool)
            );
        }
    }
}
