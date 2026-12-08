use std::{collections::VecDeque, time::Duration};

use octoii_core::browser::{BrowserDiagnosticKind, BrowserError};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};

const MAX_PACKET: usize = 8 * 1024 * 1024;
const MAX_EVENTS: usize = 192;
const DEADLINE: Duration = Duration::from_secs(5);

pub(super) enum Event {
    Attached {
        from: Option<String>,
        session: String,
        target: String,
        kind: String,
    },
    Detached(String),
    Invalidated(Option<String>),
    Dialog {
        session: Option<String>,
        open: bool,
    },
    Diagnostic(BrowserDiagnosticKind, String),
}

pub(super) struct Pipe {
    read: BufReader<UnixStream>,
    write: UnixStream,
    id: u64,
    failed: bool,
    events: VecDeque<Event>,
}

impl Pipe {
    pub(super) fn new(read: UnixStream, write: UnixStream) -> Self {
        Self {
            read: BufReader::new(read),
            write,
            id: 0,
            failed: false,
            events: VecDeque::new(),
        }
    }

    pub(super) async fn call(
        &mut self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> Result<Value, BrowserError> {
        self.call_mode(session, method, params, false).await
    }

    pub(super) async fn read_call(
        &mut self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> Result<Value, BrowserError> {
        self.call_mode(session, method, params, true).await
    }

    async fn call_mode(
        &mut self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
        interrupt_on_dialog: bool,
    ) -> Result<Value, BrowserError> {
        if self.failed {
            return Err(disconnected());
        }
        self.id = self.id.checked_add(1).ok_or_else(disconnected)?;
        let id = self.id;
        let mut request = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        let mut bytes = serde_json::to_vec(&request).map_err(|_| invalid_packet())?;
        if bytes.len() >= MAX_PACKET {
            return Err(invalid_packet());
        }
        bytes.push(0);
        // Any cancelled call leaves the transport poisoned. A following operation
        // must never mistake its late response for the current request.
        self.failed = true;
        let response = timeout(DEADLINE, self.exchange(id, &bytes, interrupt_on_dialog))
            .await
            .map_err(|_| BrowserError::Driver("Chromium request timed out".into()))??;
        self.failed = false;
        let Some(response) = response else {
            return Err(BrowserError::Driver(
                "Chromium page is awaiting a dialog".into(),
            ));
        };
        if response.get("error").is_some() {
            return Err(BrowserError::Driver(format!("Chromium rejected {method}")));
        }
        response.get("result").cloned().ok_or_else(invalid_packet)
    }

    async fn exchange(
        &mut self,
        id: u64,
        bytes: &[u8],
        interrupt_on_dialog: bool,
    ) -> Result<Option<Value>, BrowserError> {
        self.write
            .write_all(bytes)
            .await
            .map_err(|_| disconnected())?;
        loop {
            let value = self.read_packet().await?;
            if value["id"].as_u64() == Some(id) {
                return Ok(Some(value));
            }
            if let Some(event) = Event::decode(&value) {
                if self.events.len() >= MAX_EVENTS {
                    if matches!(event, Event::Diagnostic(..)) {
                        continue;
                    }
                    if let Some(index) = self
                        .events
                        .iter()
                        .position(|event| matches!(event, Event::Diagnostic(..)))
                    {
                        self.events.remove(index);
                    } else {
                        return Err(invalid_packet());
                    }
                }
                let interrupted =
                    interrupt_on_dialog && matches!(&event, Event::Dialog { open: true, .. });
                self.events.push_back(event);
                if interrupted {
                    // The old renderer reply may arrive after the dialog is
                    // handled; the next request has its own sequence ID.
                    return Ok(None);
                }
            }
        }
    }

    async fn read_packet(&mut self) -> Result<Value, BrowserError> {
        let mut frame = Vec::new();
        loop {
            let segment = self.read.fill_buf().await.map_err(|_| disconnected())?;
            if segment.is_empty() {
                return Err(disconnected());
            }
            let end = segment.iter().position(|&byte| byte == 0);
            let len = end.unwrap_or(segment.len());
            if frame.len() + len > MAX_PACKET {
                return Err(invalid_packet());
            }
            frame.extend_from_slice(&segment[..len]);
            self.read.consume(len + usize::from(end.is_some()));
            if end.is_some() {
                return serde_json::from_slice(&frame).map_err(|_| invalid_packet());
            }
        }
    }

    pub(super) fn take_events(&mut self) -> VecDeque<Event> {
        std::mem::take(&mut self.events)
    }
}

impl Event {
    fn decode(value: &Value) -> Option<Self> {
        let method = value["method"].as_str()?;
        let params = &value["params"];
        let parent = || identifier(&value["sessionId"]);
        match method {
            "Target.attachedToTarget" => Some(Self::Attached {
                from: parent(),
                session: identifier(&params["sessionId"])?,
                target: identifier(&params["targetInfo"]["targetId"])?,
                kind: identifier(&params["targetInfo"]["type"])?,
            }),
            "Target.detachedFromTarget" => Some(Self::Detached(identifier(&params["sessionId"])?)),
            "Page.frameNavigated" | "Page.frameDetached" | "Runtime.executionContextsCleared" => {
                Some(Self::Invalidated(parent()))
            }
            "Page.javascriptDialogOpening" | "Page.javascriptDialogClosed" => Some(Self::Dialog {
                session: parent(),
                open: method == "Page.javascriptDialogOpening",
            }),
            "Runtime.consoleAPICalled" => {
                let label = match params["type"].as_str()? {
                    "error" | "assert" => "Console error",
                    "warning" => "Console warning",
                    "info" | "log" => "Console message",
                    _ => return None,
                };
                Some(Self::Diagnostic(
                    BrowserDiagnosticKind::Console,
                    label.into(),
                ))
            }
            "Runtime.exceptionThrown" => Some(Self::Diagnostic(
                BrowserDiagnosticKind::PageError,
                "Uncaught page error".into(),
            )),
            "Network.loadingFailed" if params["canceled"] != true => Some(Self::Diagnostic(
                BrowserDiagnosticKind::RequestFailed,
                "Network request failed".into(),
            )),
            "Network.responseReceived" => {
                let status = params["response"]["status"].as_u64()?;
                (400..=599).contains(&status).then(|| {
                    Self::Diagnostic(
                        BrowserDiagnosticKind::RequestFailed,
                        format!("HTTP request failed ({status})"),
                    )
                })
            }
            _ => None,
        }
    }
}

pub(super) fn identifier(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.is_empty()
        || text.len() > 128
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(text.into())
}

fn invalid_packet() -> BrowserError {
    BrowserError::Driver("invalid or oversized Chromium protocol frame".into())
}

fn disconnected() -> BrowserError {
    BrowserError::Driver("Chromium control pipe closed".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pipe_preserves_fragmented_frames_and_projects_events_without_payload() {
        let (reader, mut remote_write) = UnixStream::pair().unwrap();
        let (writer, mut remote_read) = UnixStream::pair().unwrap();
        let mut pipe = Pipe::new(reader, writer);
        let fake = tokio::spawn(async move {
            let mut request = Vec::new();
            BufReader::new(&mut remote_read)
                .read_until(0, &mut request)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&request[..request.len() - 1]).unwrap()["id"],
                1
            );
            remote_write.write_all(br#"{"method":"Runtime.consoleAPICalled","params":{"type":"error","args":["private"]}}"#).await.unwrap();
            remote_write.write_all(b"\0{\"id\":1").await.unwrap();
            remote_write
                .write_all(b",\"result\":{\"ok\":true}}\0")
                .await
                .unwrap();
        });
        assert_eq!(
            pipe.call(None, "Browser.getVersion", json!({}))
                .await
                .unwrap()["ok"],
            true
        );
        let event = pipe.take_events().pop_front().unwrap();
        assert!(
            matches!(event, Event::Diagnostic(BrowserDiagnosticKind::Console, text) if text == "Console error")
        );
        fake.await.unwrap();
    }
}
