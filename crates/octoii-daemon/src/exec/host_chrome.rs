//! Host-owned Chromium over its private DevTools pipe.

mod pipe;
mod process;
mod scope;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Cursor,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use octoii_core::browser::{
    BrowserColorScheme, BrowserDiagnostic, BrowserDiagnosticKind, BrowserError, BrowserModifier,
    BrowserOp, BrowserTarget, BrowserViewport, PageElement, PageState, PageView,
    normalize_http_url,
};
use octoii_protocol::browser::{BrowserUpload, MAX_BROWSER_UPLOAD_BYTES};
use serde::Deserialize;
use serde_json::{Value, json};

use pipe::{Event, Pipe, identifier};
use process::Process;
use scope::Scope;

const SCRIPT: &str = include_str!("host_chrome/page.js");
const WORLD: &str = "octoii.browser";
const MAX_FRAMES: usize = 24;
const MAX_ELEMENTS: usize = 192;
const MAX_DIAGNOSTICS: usize = 64;
const MAX_PNG: usize = 4 * 1024 * 1024;

pub(crate) struct CapturedPng {
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Frame {
    session: String,
    id: String,
}

pub(crate) struct Chrome {
    wire: Pipe,
    process: Process,
    scope: Option<Scope>,
    target: String,
    root: String,
    sessions: BTreeSet<String>,
    contexts: BTreeMap<Frame, i64>,
    refs: BTreeMap<String, Frame>,
    focused: Option<Frame>,
    dialog: Option<String>,
    diagnostics: VecDeque<BrowserDiagnostic>,
    cursor: u64,
    state: PageState,
}

#[derive(Deserialize)]
struct Projection {
    title: String,
    loading: bool,
    elements: Vec<PageElement>,
}

pub(crate) fn available() -> bool {
    process::discover().is_some()
}

impl Chrome {
    pub(crate) async fn open(
        url: &str,
        viewport: Option<BrowserViewport>,
    ) -> Result<Self, BrowserError> {
        Self::launch(url, viewport, None).await
    }

    pub(crate) async fn open_scoped(
        url: &str,
        viewport: Option<BrowserViewport>,
        ports: BTreeSet<u16>,
    ) -> Result<Self, BrowserError> {
        let scope = Scope::bind(url, ports).await?;
        Self::launch(url, viewport, Some(scope)).await
    }

    async fn launch(
        url: &str,
        viewport: Option<BrowserViewport>,
        scope: Option<Scope>,
    ) -> Result<Self, BrowserError> {
        let url = normalize_http_url(url)?;
        let viewport = viewport.unwrap_or(BrowserViewport {
            width: 1280,
            height: 720,
            color_scheme: None,
        });
        viewport.validate()?;
        let executable = process::discover().ok_or(BrowserError::HostUnsupported)?;
        let (process, mut wire) = Process::start(&executable, scope.as_ref().map(Scope::proxy))?;
        let result = wire
            .call(
                None,
                "Target.createTarget",
                json!({"url":"about:blank", "background":true}),
            )
            .await?;
        let target = identifier(&result["targetId"]).ok_or_else(invalid_reply)?;
        let result = wire
            .call(
                None,
                "Target.attachToTarget",
                json!({"targetId":target,"flatten":true}),
            )
            .await?;
        let root = identifier(&result["sessionId"]).ok_or_else(invalid_reply)?;
        wire.call(
            None,
            "Browser.setDownloadBehavior",
            json!({"behavior":"deny"}),
        )
        .await?;
        let mut chrome = Self {
            wire,
            process,
            scope,
            target,
            root: root.clone(),
            sessions: BTreeSet::from([root]),
            contexts: BTreeMap::new(),
            refs: BTreeMap::new(),
            focused: None,
            dialog: None,
            diagnostics: VecDeque::new(),
            cursor: 0,
            state: PageState::default(),
        };
        chrome.enable(&chrome.root.clone()).await?;
        chrome.resize(viewport).await?;
        chrome.navigate(&url).await?;
        Ok(chrome)
    }

    async fn root_call(
        &mut self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, BrowserError> {
        self.wire.call(Some(&self.root), method, params).await
    }

    async fn enable(&mut self, session: &str) -> Result<(), BrowserError> {
        for method in ["Page.enable", "Runtime.enable", "Network.enable"] {
            self.wire.call(Some(session), method, json!({})).await?;
        }
        self.wire
            .call(
                Some(session),
                "Target.setAutoAttach",
                json!({
                    "autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true,
                    "filter":[{"type":"iframe"},{"type":"page"},{"exclude":true}],
                }),
            )
            .await?;
        Ok(())
    }

    async fn settle(&mut self) -> Result<(), BrowserError> {
        for _ in 0..MAX_FRAMES {
            let events = self.wire.take_events();
            if events.is_empty() {
                return Ok(());
            }
            for event in events {
                match event {
                    Event::Attached {
                        from,
                        session,
                        target,
                        kind,
                    } => {
                        // The explicit browser-level attach also emits this
                        // event. Its session is already configured and owned.
                        if self.sessions.contains(&session) {
                            continue;
                        }
                        if kind == "iframe"
                            && from
                                .as_ref()
                                .is_some_and(|from| self.sessions.contains(from))
                            && self.sessions.len() < MAX_FRAMES
                        {
                            self.sessions.insert(session.clone());
                            self.enable(&session).await?;
                            self.wire
                                .call(Some(&session), "Runtime.runIfWaitingForDebugger", json!({}))
                                .await?;
                        } else if target != self.target && kind == "page" {
                            self.wire
                                .call(None, "Target.closeTarget", json!({"targetId":target}))
                                .await?;
                        } else {
                            // Extra attachments are never retained or inspected.
                            self.wire
                                .call(Some(&session), "Runtime.runIfWaitingForDebugger", json!({}))
                                .await?;
                            self.wire
                                .call(
                                    None,
                                    "Target.detachFromTarget",
                                    json!({"sessionId":session}),
                                )
                                .await?;
                        }
                    }
                    Event::Detached(session) => {
                        self.sessions.remove(&session);
                        self.invalidate(Some(&session));
                    }
                    Event::Invalidated(session) => self.invalidate(session.as_deref()),
                    Event::Dialog { session, open } => {
                        self.dialog = open.then(|| session.unwrap_or_else(|| self.root.clone()));
                        if open {
                            self.record_diagnostic(
                                BrowserDiagnosticKind::Console,
                                "Page dialog opened".into(),
                            );
                        }
                    }
                    Event::Diagnostic(kind, message) => {
                        self.record_diagnostic(kind, message);
                    }
                }
            }
        }
        Err(invalid_reply())
    }

    fn invalidate(&mut self, session: Option<&str>) {
        if session.is_none_or(|id| id == self.root) {
            self.state.loading = true;
        }
        self.contexts
            .retain(|frame, _| session.is_some_and(|id| frame.session != id));
        self.refs
            .retain(|_, frame| session.is_some_and(|id| frame.session != id));
        if self
            .focused
            .as_ref()
            .is_some_and(|frame| session.is_none_or(|id| frame.session == id))
        {
            self.focused = None;
        }
    }

    fn record_diagnostic(&mut self, kind: BrowserDiagnosticKind, message: String) {
        self.cursor = self.cursor.saturating_add(1);
        if self.diagnostics.len() >= MAX_DIAGNOSTICS {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(BrowserDiagnostic {
            seq: self.cursor,
            kind,
            message,
        });
    }

    async fn frames(&mut self) -> Result<Vec<Frame>, BrowserError> {
        let tree = self
            .wire
            .read_call(Some(&self.root), "Page.getFrameTree", json!({}))
            .await?;
        let mut frames = BTreeMap::new();
        let root_id = identifier(&tree["frameTree"]["frame"]["id"]).ok_or_else(invalid_reply)?;
        let root_url = tree["frameTree"]["frame"]["url"]
            .as_str()
            .ok_or_else(invalid_reply)?;
        if self
            .scope
            .as_ref()
            .is_some_and(|scope| !scope.allows(root_url))
        {
            return Err(invalid(
                "top-level page left the authorized Chromium origin",
            ));
        }
        if let Some(url) = public_url(root_url) {
            self.state.url = url;
        }
        collect_frames(
            &tree["frameTree"],
            &self.root,
            self.scope.as_ref(),
            &mut frames,
        );
        self.settle().await?;
        for session in self.sessions.clone() {
            if session == self.root {
                continue;
            }
            if let Ok(tree) = self
                .wire
                .read_call(Some(&session), "Page.getFrameTree", json!({}))
                .await
            {
                collect_frames(
                    &tree["frameTree"],
                    &session,
                    self.scope.as_ref(),
                    &mut frames,
                );
            } else {
                self.settle().await?;
                if self.dialog.is_some() {
                    break;
                }
            }
        }
        let main = frames.remove(&root_id).ok_or_else(invalid_reply)?;
        if main.session != self.root {
            return Err(invalid_reply());
        }
        Ok(std::iter::once(main).chain(frames.into_values()).collect())
    }

    async fn execute(&mut self, frame: &Frame, args: Value) -> Result<Value, BrowserError> {
        let context = if let Some(context) = self.contexts.get(frame) {
            *context
        } else {
            let result = self
                .wire
                .read_call(
                    Some(&frame.session),
                    "Page.createIsolatedWorld",
                    json!({"frameId":frame.id,"worldName":WORLD}),
                )
                .await?;
            let context = result["executionContextId"]
                .as_i64()
                .ok_or_else(invalid_reply)?;
            self.evaluate(frame, context, SCRIPT, true).await?;
            self.contexts.insert(frame.clone(), context);
            context
        };
        let observing = args["op"] == "inspect";
        let args = serde_json::to_string(&args).map_err(|_| invalid_reply())?;
        self.evaluate(
            frame,
            context,
            &format!("globalThis.__octoiiHostPage({args})"),
            observing,
        )
        .await
    }

    async fn evaluate(
        &mut self,
        frame: &Frame,
        context: i64,
        expression: &str,
        observing: bool,
    ) -> Result<Value, BrowserError> {
        let params = json!({
            // This only permits the fixed controller code in its isolated
            // world. The page's own CSP and network policy stay in force.
            "expression":expression,"contextId":context,"returnByValue":true,"allowUnsafeEvalBlockedByCSP":true,
        });
        let value = if observing {
            self.wire
                .read_call(Some(&frame.session), "Runtime.evaluate", params)
                .await?
        } else {
            self.wire
                .call(Some(&frame.session), "Runtime.evaluate", params)
                .await?
        };
        if value.get("exceptionDetails").is_some() {
            return Err(BrowserError::StaleElement);
        }
        Ok(value["result"]["value"].clone())
    }

    pub(crate) async fn observe(&mut self, after: Option<u64>) -> Result<PageView, BrowserError> {
        // A browser-process round trip drains modal events without depending on
        // the potentially paused renderer. A page action is never replayed.
        self.wire
            .call(None, "Browser.getVersion", json!({}))
            .await?;
        self.settle().await?;
        if self.dialog.is_some() {
            return Ok(self.view(after, Vec::new()));
        }
        for _ in 0..2 {
            let result = self.observe_once(after).await;
            if result.is_err() {
                self.settle().await?;
                if self.dialog.is_some() {
                    return Ok(self.view(after, Vec::new()));
                }
            }
            match result {
                Err(BrowserError::StaleElement) if self.state.loading => {
                    self.invalidate(None);
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                result => return result,
            }
        }
        Ok(self.view(after, Vec::new()))
    }

    async fn observe_once(&mut self, after: Option<u64>) -> Result<PageView, BrowserError> {
        self.settle().await?;
        let frames = self.frames().await?;
        if self.dialog.is_some() {
            return Ok(self.view(after, Vec::new()));
        }
        let mut refs = BTreeMap::new();
        let mut elements = Vec::new();
        for (index, frame) in frames.iter().enumerate() {
            if elements.len() >= MAX_ELEMENTS {
                break;
            }
            let value = match self.execute(frame, json!({"op":"inspect"})).await {
                Ok(value) => value,
                Err(_) if index != 0 => {
                    self.settle().await?;
                    if self.dialog.is_some() {
                        return Ok(self.view(after, Vec::new()));
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            let projection: Projection =
                serde_json::from_value(value).map_err(|_| invalid_reply())?;
            if index == 0 {
                self.state.title = safe_label(&projection.title);
                self.state.loading = projection.loading;
            }
            for mut element in projection
                .elements
                .into_iter()
                .take(MAX_ELEMENTS - elements.len())
            {
                if !valid_ref(&element.reference)
                    || refs.contains_key(&element.reference)
                    || !valid_role(&element.role)
                    || element.rect.is_some_and(|rect| {
                        rect.width > 65_536
                            || rect.height > 65_536
                            || rect.x.unsigned_abs() > 65_536
                            || rect.y.unsigned_abs() > 65_536
                    })
                {
                    continue;
                }
                element.parent = element.parent.filter(|id| refs.get(id) == Some(frame));
                element.name = safe_label(&element.name);
                refs.insert(element.reference.clone(), frame.clone());
                elements.push(element);
            }
        }
        self.refs = refs;
        self.settle().await?;
        Ok(self.view(after, elements))
    }

    fn view(&self, after: Option<u64>, elements: Vec<PageElement>) -> PageView {
        let diagnostics = self
            .diagnostics
            .iter()
            .filter(|entry| after.is_none_or(|cursor| entry.seq > cursor))
            .cloned()
            .collect();
        PageView {
            state: self.state.clone(),
            elements,
            diagnostics,
            cursor: self.cursor,
            screenshot: None,
        }
    }

    pub(crate) async fn screenshot(&mut self) -> Result<CapturedPng, BrowserError> {
        let result = self
            .root_call(
                "Page.captureScreenshot",
                json!({ "format":"png", "fromSurface":true,"captureBeyondViewport":false }),
            )
            .await?;
        let data = result["data"]
            .as_str()
            .filter(|data| data.len() <= MAX_PNG.div_ceil(3) * 4)
            .ok_or(BrowserError::CaptureUnavailable)?;
        let png = STANDARD
            .decode(data)
            .map_err(|_| BrowserError::CaptureUnavailable)?;
        if png.len() > MAX_PNG {
            return Err(BrowserError::CaptureUnavailable);
        }
        let mut decoder = png::Decoder::new(Cursor::new(&png));
        let info = decoder
            .read_header_info()
            .map_err(|_| BrowserError::CaptureUnavailable)?;
        let (width, height) = (info.width, info.height);
        if !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
            return Err(BrowserError::CaptureUnavailable);
        }
        Ok(CapturedPng { width, height, png })
    }

    pub(crate) async fn act(&mut self, op: BrowserOp) -> Result<PageState, BrowserError> {
        op.validate()?;
        self.settle().await?;
        match op {
            BrowserOp::Navigate {
                target: BrowserTarget::Url(url),
            } => self.navigate(&url).await?,
            BrowserOp::Navigate { .. } => {
                return Err(invalid("HostPort must be resolved by the authorized host"));
            }
            BrowserOp::Back => self.history(-1).await?,
            BrowserOp::Forward => self.history(1).await?,
            BrowserOp::Reload => {
                self.root_call("Page.reload", json!({})).await?;
                self.invalidate(None);
                self.state.loading = true;
            }
            BrowserOp::Resize { viewport } => self.resize(viewport).await?,
            BrowserOp::Dialog {
                accept,
                prompt_text,
            } => {
                let mut params = json!({"accept":accept});
                if let Some(prompt_text) = prompt_text {
                    params["promptText"] = json!(prompt_text);
                }
                let session = self.dialog.as_deref().unwrap_or(&self.root);
                self.wire
                    .call(Some(session), "Page.handleJavaScriptDialog", params)
                    .await?;
            }
            BrowserOp::Eval { .. } => {
                return Err(unavailable("Chromium accepts only typed operations"));
            }
            BrowserOp::Upload { .. } => {
                return Err(unavailable("Chromium upload requires daemon-vetted bytes"));
            }
            BrowserOp::Click { target } => {
                self.target_act(&target, json!({"op":"click","target":target}))
                    .await?
            }
            BrowserOp::Type {
                target,
                text,
                clear,
            } => {
                self.target_act(
                    &target,
                    json!({"op":"type","target":target,"text":text,"clear":clear}),
                )
                .await?
            }
            BrowserOp::Select { target, values } => {
                self.target_act(
                    &target,
                    json!({"op":"select","target":target,"values":values}),
                )
                .await?
            }
            BrowserOp::Hover { target } => {
                self.target_act(&target, json!({"op":"hover","target":target}))
                    .await?
            }
            BrowserOp::Scroll {
                target: Some(target),
                dx,
                dy,
            } => {
                self.target_act(
                    &target,
                    json!({"op":"scroll","target":target,"dx":dx,"dy":dy}),
                )
                .await?
            }
            BrowserOp::Scroll {
                target: None,
                dx,
                dy,
            } => {
                let frame = self
                    .frames()
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(invalid_reply)?;
                self.dom_act(&frame, json!({"op":"scroll","dx":dx,"dy":dy}))
                    .await?;
            }
            BrowserOp::Press { key, modifiers } => {
                let frame = if let Some(frame) = self.focused.clone() {
                    frame
                } else {
                    self.frames()
                        .await?
                        .into_iter()
                        .next()
                        .ok_or_else(invalid_reply)?
                };
                self.dom_act(&frame, json!({"op":"press","key":key,
                    "shift":modifiers.contains(&BrowserModifier::Shift),"control":modifiers.contains(&BrowserModifier::Control),
                    "alt":modifiers.contains(&BrowserModifier::Alt),"meta":modifiers.contains(&BrowserModifier::Meta),
                })).await?;
            }
        }
        self.settle().await?;
        Ok(self.state.clone())
    }

    pub(crate) async fn upload(
        &mut self,
        reference: &str,
        files: Vec<BrowserUpload>,
    ) -> Result<PageState, BrowserError> {
        let mode = if self.scope.is_some() {
            crate::browser::HostBrowserMode::ScopedPeer
        } else {
            crate::browser::HostBrowserMode::Local
        };
        mode.authorize_upload()?;
        let total = files
            .iter()
            .try_fold(0usize, |size, file| size.checked_add(file.bytes.len()));
        if !(1..=8).contains(&files.len())
            || total.is_none_or(|size| size > MAX_BROWSER_UPLOAD_BYTES)
            || files.iter().any(|file| {
                file.name.is_empty()
                    || file.name.len() > 255
                    || matches!(file.name.as_str(), "." | "..")
                    || file
                        .name
                        .contains(|c: char| c.is_control() || matches!(c, '/' | '\\'))
            })
        {
            return Err(invalid("invalid approved upload"));
        }
        self.settle().await?;
        self.target_act(
            reference,
            json!({"op":"upload","target":reference,"files":files}),
        )
        .await?;
        Ok(self.state.clone())
    }

    async fn target_act(&mut self, target: &str, args: Value) -> Result<(), BrowserError> {
        let frame = self
            .refs
            .get(target)
            .cloned()
            .ok_or(BrowserError::StaleElement)?;
        self.dom_act(&frame, args).await?;
        self.focused = Some(frame);
        Ok(())
    }

    async fn dom_act(&mut self, frame: &Frame, args: Value) -> Result<(), BrowserError> {
        match self.execute(frame, args).await?.as_str() {
            Some("ok") => Ok(()),
            Some("stale") => Err(BrowserError::StaleElement),
            Some("unsupported") => {
                Err(unavailable("element does not support the requested action"))
            }
            _ => Err(invalid_reply()),
        }
    }

    async fn resize(&mut self, viewport: BrowserViewport) -> Result<(), BrowserError> {
        viewport.validate()?;
        self.root_call("Emulation.setDeviceMetricsOverride", json!({
            "width":viewport.width,"height":viewport.height,"deviceScaleFactor":1,"mobile":false,
        })).await?;
        let features = viewport
            .color_scheme
            .map(|scheme| {
                json!({"name":"prefers-color-scheme", "value":match scheme {
                    BrowserColorScheme::Light => "light", BrowserColorScheme::Dark => "dark",
                }})
            })
            .into_iter()
            .collect::<Vec<_>>();
        self.root_call("Emulation.setEmulatedMedia", json!({"features":features}))
            .await?;
        Ok(())
    }

    async fn navigate(&mut self, url: &str) -> Result<(), BrowserError> {
        let url = normalize_http_url(url)?;
        self.check_destination(&url)?;
        let result = self.root_call("Page.navigate", json!({"url":url})).await?;
        check_navigation_result(&result)?;
        self.invalidate(None);
        self.state = PageState {
            url: public_url(&url).unwrap_or_default(),
            loading: true,
            ..Default::default()
        };
        Ok(())
    }

    async fn history(&mut self, direction: i64) -> Result<(), BrowserError> {
        let result = self
            .root_call("Page.getNavigationHistory", json!({}))
            .await?;
        let index = result["currentIndex"]
            .as_i64()
            .and_then(|index| index.checked_add(direction))
            .and_then(|index| usize::try_from(index).ok())
            .ok_or_else(|| unavailable("no page in that history direction"))?;
        let entry = result["entries"]
            .get(index)
            .ok_or_else(|| unavailable("no page in that history direction"))?;
        let url = entry["url"].as_str().ok_or_else(invalid_reply)?;
        self.check_destination(&normalize_http_url(url)?)?;
        let id = entry["id"].as_i64().ok_or_else(invalid_reply)?;
        self.root_call("Page.navigateToHistoryEntry", json!({"entryId":id}))
            .await?;
        self.invalidate(None);
        self.state = PageState {
            url: public_url(url).unwrap_or_default(),
            loading: true,
            ..Default::default()
        };
        Ok(())
    }

    fn check_destination(&self, url: &str) -> Result<(), BrowserError> {
        if self.scope.as_ref().is_some_and(|scope| !scope.allows(url)) {
            return Err(invalid("navigation leaves the authorized Chromium origin"));
        }
        Ok(())
    }

    pub(crate) async fn close(mut self) -> Result<(), BrowserError> {
        let _ = self.wire.call(None, "Browser.close", json!({})).await;
        drop(self.wire);
        self.process.reap().await
    }
}

fn check_navigation_result(result: &Value) -> Result<(), BrowserError> {
    let Some(error) = result.get("errorText").filter(|error| !error.is_null()) else {
        return Ok(());
    };
    let code = error.as_str().ok_or_else(invalid_reply)?;
    if code.is_empty() {
        return Ok(());
    }
    if code.len() <= 64
        && code.strip_prefix("net::ERR_").is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        })
    {
        tracing::debug!(net_error = code, "Chromium navigation failed");
    }
    Err(BrowserError::Driver(
        "Chromium could not load the requested page".into(),
    ))
}

fn collect_frames(
    node: &Value,
    session: &str,
    scope: Option<&Scope>,
    frames: &mut BTreeMap<String, Frame>,
) {
    if frames.len() >= MAX_FRAMES {
        return;
    }
    if let Some(id) = identifier(&node["frame"]["id"])
        && scope.is_none_or(|scope| {
            node["frame"]["url"]
                .as_str()
                .is_some_and(|url| scope.allows_frame(url))
        })
    {
        frames.insert(
            id.clone(),
            Frame {
                session: session.to_owned(),
                id,
            },
        );
    }
    if let Some(children) = node["childFrames"].as_array() {
        for child in children.iter().take(MAX_FRAMES) {
            collect_frames(child, session, scope, frames);
        }
    }
}

fn valid_ref(value: &str) -> bool {
    value.len() <= 64
        && value
            .strip_prefix('d')
            .and_then(|value| value.split_once('-'))
            .is_some_and(|(nonce, id)| {
                nonce.len() == 32
                    && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && !id.is_empty()
                    && id.bytes().all(|byte| byte.is_ascii_digit())
            })
}

fn valid_role(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
}

fn public_url(value: &str) -> Option<String> {
    let mut url = url::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

fn safe_label(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(160)
        .collect();
    let lower = cleaned.to_ascii_lowercase();
    if [
        "password",
        "credential",
        "authorization",
        "bearer",
        "cookie",
        "secret",
        "token",
        "https://",
        "http://",
        "@",
    ]
    .iter()
    .any(|part| lower.contains(part))
        || lower
            .split_whitespace()
            .any(|part| part.len() >= 32 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        String::new()
    } else {
        cleaned
    }
}

fn invalid(message: &str) -> BrowserError {
    BrowserError::InvalidRequest(message.into())
}
fn unavailable(message: &str) -> BrowserError {
    BrowserError::Unimplemented(message.into())
}
fn invalid_reply() -> BrowserError {
    BrowserError::Driver("invalid Chromium response".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::{Response, header, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use std::{
        convert::Infallible,
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::{
        net::TcpListener,
        task::JoinHandle,
        time::{sleep, timeout},
    };

    #[test]
    fn navigation_accepts_an_empty_optional_error_text() {
        for result in [
            json!({}),
            json!({"errorText": null}),
            json!({"errorText": ""}),
        ] {
            assert_eq!(check_navigation_result(&result), Ok(()));
        }
        assert_eq!(
            check_navigation_result(&json!({"errorText": "net::ERR_CONNECTION_REFUSED"})),
            Err(BrowserError::Driver(
                "Chromium could not load the requested page".into()
            ))
        );
        assert_eq!(
            check_navigation_result(&json!({"errorText": true})),
            Err(invalid_reply())
        );
    }

    struct Site {
        address: SocketAddr,
        count: Arc<AtomicUsize>,
        task: JoinHandle<()>,
    }

    impl Site {
        async fn serve(html: String) -> Self {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let count = Arc::new(AtomicUsize::new(0));
            let seen = count.clone();
            let html = Bytes::from(html);
            let task = tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let html = html.clone();
                    let seen = seen.clone();
                    tokio::spawn(async move {
                        let service = service_fn(move |_| {
                            let html = html.clone();
                            seen.fetch_add(1, Ordering::Relaxed);
                            async move {
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .header(header::CONTENT_TYPE, "text/html")
                                        .body(Full::new(html))
                                        .unwrap(),
                                )
                            }
                        });
                        let _ = http1::Builder::new()
                            .keep_alive(false)
                            .serve_connection(TokioIo::new(socket), service)
                            .await;
                    });
                }
            });
            Self {
                address,
                count,
                task,
            }
        }

        fn url(&self) -> String {
            format!("http://{}/", self.address)
        }
    }

    impl Drop for Site {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn named_element(chrome: &mut Chrome, wanted: &str) -> PageElement {
        timeout(Duration::from_secs(10), async {
            loop {
                let view = chrome.observe(None).await.unwrap();
                if let Some(element) = view.elements.into_iter().find(|el| el.name == wanted) {
                    return element;
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Chromium did not expose {wanted}"))
    }

    #[tokio::test]
    async fn real_scoped_chromium_reaches_only_authorized_frames_and_captures_png() {
        if !available() {
            return;
        }
        let child = Site::serve(r#"<button onclick="this.textContent='Handled widget'">Allowed nested control</button>"#.into()).await;
        let outside = Site::serve("<button>Outside scope</button>".into()).await;
        let primary = Site::serve(format!(
            "<h1>Primary</h1><button onclick=\"this.textContent=confirm('fixture')?'Accepted dialog':'Dismissed dialog'\">Open dialog</button><iframe src='{}'></iframe><iframe src='{}'></iframe>",
            child.url(),
            outside.url()
        ))
        .await;
        let mut chrome = Chrome::open_scoped(
            &primary.url(),
            Some(BrowserViewport {
                width: 320,
                height: 240,
                color_scheme: None,
            }),
            BTreeSet::from([primary.address.port(), child.address.port()]),
        )
        .await
        .unwrap();
        let before = named_element(&mut chrome, "Allowed nested control").await;
        chrome
            .act(BrowserOp::Click {
                target: before.reference.clone(),
            })
            .await
            .unwrap();
        let after = named_element(&mut chrome, "Handled widget").await;
        assert_eq!(before.reference, after.reference);
        let dialog_button = named_element(&mut chrome, "Open dialog").await;
        chrome
            .act(BrowserOp::Click {
                target: dialog_button.reference,
            })
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                let view = chrome.observe(None).await.unwrap();
                if view
                    .diagnostics
                    .iter()
                    .any(|entry| entry.message == "Page dialog opened")
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a typed click opens the test dialog");
        chrome
            .act(BrowserOp::Dialog {
                accept: true,
                prompt_text: None,
            })
            .await
            .unwrap();
        named_element(&mut chrome, "Accepted dialog").await;
        assert!(matches!(
            chrome
                .act(BrowserOp::Navigate {
                    target: BrowserTarget::Url(child.url())
                })
                .await,
            Err(BrowserError::InvalidRequest(_))
        ));
        let capture = chrome.screenshot().await.unwrap();
        assert_eq!((capture.width, capture.height), (320, 240));
        assert!(capture.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(outside.count.load(Ordering::Relaxed), 0);
        chrome.close().await.unwrap();
    }
}
