//! Pane-local native WebKit controller. Only verified host commands start work.

mod transport;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex},
};

use octara::{App, module::ModuleError, prelude::*};
use octara_kit::button;
use octara_modules::webview::{
    self, NavigationDecision, NavigationState, RpcMethod, ScriptInjectionTime, WebViewCommand,
    WebViewEvent, WebViewProfile, WebViewProps, WebViewSandboxPolicy, WebViewScript,
};
use octoii_client::{
    browser::{BrowserCommand, BrowserCommandReply, BrowserCommandResult, BrowserPane},
    rpc::PaneRef,
};
use octoii_core::{
    BlockKind, BlockRef, HostId,
    browser::{
        BrowserDiagnostic, BrowserError, BrowserHandle, BrowserLocation, BrowserOwner,
        BrowserProfile, BrowserTarget, PageState, PageView,
    },
};
use octoii_ui::chrome::BrowserPresentation;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use transport::{
    Action, BridgeCommand, BridgeReply, MAX_DIAGNOSTICS, NativeUrl, Picked, RawDiagnostic,
    bad_reply, safe_label, valid_page,
};

const BRIDGE: &str = include_str!("octoii-browser-bridge.js");
type Reply = oneshot::Receiver<BrowserCommandResult>;
type MountKey = (WindowId, BlockRef);

#[derive(Clone, Default)]
pub(super) struct BrowserMount {
    host: Option<HostId>,
    sequence: Rc<Cell<u64>>,
    mounted: Rc<RefCell<BTreeMap<MountKey, Mounted>>>,
}

#[derive(Clone)]
struct Mounted {
    epoch: u64,
    pane: PaneRef,
    view_id: String,
    live: Arc<Mutex<Live>>,
    source: Signal<BrowserPane>,
    closed: Signal<bool>,
    controlled: Signal<bool>,
}

struct Live {
    config: BrowserPane,
    scope: NavigationScope,
    capability: String,
    nav: NavigationState,
    page: Option<String>,
    raw_cursor: u64,
    cursor: u64,
    diagnostics: VecDeque<BrowserDiagnostic>,
    next_request: u64,
    pending: Option<Pending>,
    human_veto: bool,
    report_veto: bool,
    dirty: bool,
    closed: bool,
}

struct Pending {
    id: String,
    kind: PendingKind,
    reply: oneshot::Sender<BrowserCommandResult>,
}

#[derive(Clone, Copy)]
enum PendingKind {
    Inspect(Option<u64>),
    Act { human: bool },
    Cite,
}

#[derive(Clone)]
struct NavigationScope {
    origin: String,
    path_prefix: Option<String>,
}

impl NavigationScope {
    fn new(config: &BrowserPane, resolved: &NativeUrl) -> Result<Self, BrowserError> {
        let path_prefix = if matches!(config.target, BrowserTarget::HostPort { .. }) {
            let token = resolved
                .url
                .strip_prefix(&resolved.origin)
                .and_then(|rest| rest.strip_prefix('/'))
                .and_then(|path| path.split_once('/'))
                .map(|(token, _)| token)
                .filter(|token| {
                    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .ok_or_else(|| {
                    BrowserError::InvalidRequest("invalid native HostPort lease".into())
                })?;
            if !resolved.origin.starts_with("http://127.0.0.1:")
                || config.profile != BrowserProfile::Ephemeral
            {
                return Err(BrowserError::InvalidRequest(
                    "HostPort requires an ephemeral loopback view".into(),
                ));
            }
            Some(format!("/{token}/"))
        } else {
            None
        };
        Ok(Self {
            origin: resolved.origin.clone(),
            path_prefix,
        })
    }

    fn allows(&self, address: &str) -> bool {
        NativeUrl::parse(address).is_ok_and(|parsed| {
            parsed.origin == self.origin
                && self.path_prefix.as_ref().is_none_or(|prefix| {
                    parsed
                        .url
                        .strip_prefix(&self.origin)
                        .is_some_and(|path| path.starts_with(prefix))
                })
        })
    }

    fn project(&self, target: &BrowserTarget, current: &str, private: bool) -> String {
        match target {
            BrowserTarget::HostPort { host, port, path } => {
                let actual = current
                    .strip_prefix(&self.origin)
                    .and_then(|rest| rest.strip_prefix(self.path_prefix.as_deref()?));
                let path = actual
                    .map(|path| format!("/{path}"))
                    .unwrap_or_else(|| path.clone());
                format!(
                    "hostport://{host}:{port}{}",
                    path.split(['?', '#']).next().unwrap_or("/")
                )
            }
            BrowserTarget::Url(_) if self.allows(current) => {
                if private {
                    current.to_owned()
                } else {
                    current
                        .split(['?', '#'])
                        .next()
                        .unwrap_or_default()
                        .to_owned()
                }
            }
            BrowserTarget::Url(_) => String::new(),
        }
    }
}

impl BrowserMount {
    pub(super) fn for_host(host: HostId) -> Self {
        Self {
            host: Some(host),
            ..Self::default()
        }
    }

    pub(super) fn view(&self, b: &mut BuildCx<'_>, pane: &PaneRef, config: &BrowserPane) -> El {
        match self.mount_view(b, pane, config) {
            Ok(view) => view,
            Err(_) => text("Native browser unavailable"),
        }
    }

    fn mount_view(
        &self,
        b: &mut BuildCx<'_>,
        pane: &PaneRef,
        config: &BrowserPane,
    ) -> Result<El, BrowserError> {
        if config.handle.session != pane.block.session_id
            || pane.kind != BlockKind::Browser(config.handle)
            || !valid_authority(config)
        {
            return Err(BrowserError::UnknownHandle);
        }
        config.profile.validate(BrowserLocation::Client)?;
        if let Some(viewport) = config.viewport {
            viewport.validate()?;
            if viewport.color_scheme.is_some() {
                return Err(transport::unavailable(
                    "native color scheme override is unavailable",
                ));
            }
        }
        let resolved = NativeUrl::parse(&config.native_url)?;
        let scope = NavigationScope::new(config, &resolved)?;
        let epoch = self
            .sequence
            .get()
            .checked_add(1)
            .ok_or(BrowserError::ClientUnavailable)?;
        self.sequence.set(epoch);
        let key = (b.window(), pane.block);
        let host = self.host;
        let capability = capability();
        let controlled = b.signal(config.controller == BrowserOwner::Human);
        let closed = b.signal(false);
        let source = b.signal(config.clone());
        let live = Arc::new(Mutex::new(Live {
            config: config.clone(),
            scope: scope.clone(),
            capability: capability.clone(),
            nav: NavigationState {
                url: Some(resolved.url.clone()),
                loading: true,
                ..Default::default()
            },
            page: None,
            raw_cursor: 0,
            cursor: epoch.saturating_mul(1 << 32),
            diagnostics: VecDeque::new(),
            next_request: 0,
            pending: None,
            human_veto: false,
            report_veto: false,
            dirty: true,
            closed: false,
        }));
        let view_id = format!("native-browser-{epoch}");
        let mounted = Mounted {
            epoch,
            pane: pane.clone(),
            view_id: view_id.clone(),
            live: live.clone(),
            source,
            closed,
            controlled,
        };
        if let Some(previous) = self.mounted.borrow_mut().insert(key, mounted) {
            previous.live.lock().expect("browser mount").close();
        }
        b.on_cleanup({
            let mounts = self.mounted.clone();
            let live = live.clone();
            move |_| {
                live.lock().expect("browser mount").close();
                let mut mounts = mounts.borrow_mut();
                if mounts
                    .get(&key)
                    .is_some_and(|mounted| mounted.epoch == epoch)
                {
                    mounts.remove(&key);
                }
            }
        });

        Ok(vstack()
            .grow(1.)
            .basis(0)
            .min_width(0)
            .min_height(0)
            .relative()
            .child(show(move |r| !r.get(closed), {
                let live = live.clone();
                move |_| {
                    keyed(
                        move |r| r.with(source, |config| ProfileKey(config.profile.clone())),
                        {
                            let view_id = view_id.clone();
                            let live = live.clone();
                            move |_, _| {
                                webview::view({
                                    let live = live.clone();
                                    move |r: &mut ReadCx<'_>| {
                                        view_props(&r.get(source), live.clone(), host)
                                    }
                                })
                                .test_id(view_id.clone())
                                .grow(1.)
                                .min_width(0)
                                .min_height(0)
                                .style_with(move |r, style| {
                                    if let Some(viewport) = r.with(source, |config| config.viewport)
                                    {
                                        style
                                            .grow(0.)
                                            .shrink(0.)
                                            .width(i32::from(viewport.width))
                                            .height(i32::from(viewport.height))
                                    } else {
                                        style
                                    }
                                })
                                .on_typed_native::<WebViewEvent>({
                                    let live = live.clone();
                                    move |w, _, event| {
                                        let mut live = live.lock().expect("browser mount");
                                        live.event(event);
                                        w.set_if_changed(controlled, live.human_controlled());
                                    }
                                })
                            }
                        },
                    )
                }
            }))
            .child(show(
                move |r| !r.get(closed) && !r.get(controlled),
                move |_| {
                    let live = live.clone();
                    button("Take control to interact")
                        .ghost()
                        // An actual painted quad keeps AppKit input out of the
                        // native underlay until the human takes this pane.
                        .background(ColorToken::Surface)
                        .opacity(0.18)
                        .absolute()
                        .fill()
                        .test_id("native-browser-take-control")
                        .on_tap(move |w| {
                            live.lock().expect("browser mount").take_control();
                            w.set_if_changed(controlled, true);
                        })
                },
            )))
    }

    fn get(&self, window: WindowId, pane: &PaneRef) -> Result<Mounted, BrowserError> {
        self.mounted
            .borrow()
            .get(&(window, pane.block))
            .filter(|mounted| mounted.pane == *pane)
            .cloned()
            .ok_or(BrowserError::UnknownHandle)
    }

    pub(super) fn revision(&self, window: WindowId, pane: &PaneRef) -> Option<u64> {
        let mounted = self.get(window, pane).ok()?;
        let live = mounted.live.lock().ok()?;
        (!live.closed).then_some(live.config.revision)
    }

    pub(super) fn take_control(&self, window: WindowId, pane: &PaneRef) -> bool {
        let Ok(mounted) = self.get(window, pane) else {
            return false;
        };
        let mut live = mounted.live.lock().expect("browser mount");
        if live.closed {
            return false;
        }
        live.take_control();
        true
    }

    pub(super) fn take_takeovers(&self, window: WindowId) -> Vec<(PaneRef, BrowserHandle)> {
        self.mounted
            .borrow()
            .iter()
            .filter_map(|(&(owner, _), mounted)| {
                if owner != window {
                    return None;
                }
                let mut live = mounted.live.lock().ok()?;
                (!live.closed && std::mem::take(&mut live.report_veto))
                    .then(|| (mounted.pane.clone(), live.config.handle))
            })
            .collect()
    }

    pub(super) fn take_presentations(
        &self,
        window: WindowId,
    ) -> Vec<(PaneRef, BrowserHandle, BrowserPresentation)> {
        self.mounted
            .borrow()
            .iter()
            .filter_map(|(&(owner, _), mounted)| {
                if owner != window {
                    return None;
                }
                let mut live = mounted.live.lock().ok()?;
                (!live.closed && std::mem::take(&mut live.dirty)).then(|| {
                    (
                        mounted.pane.clone(),
                        live.config.handle,
                        live.presentation(),
                    )
                })
            })
            .collect()
    }

    pub(super) fn operate(
        &self,
        app: &mut App,
        window: WindowId,
        pane: &PaneRef,
        command: BrowserCommand,
    ) -> Result<Reply, BrowserError> {
        let mount = self.get(window, pane)?;
        app.update_window(window, |w| mount.operate(w, command))
            .map_err(|_| BrowserError::ClientUnavailable)?
    }
}

impl Mounted {
    fn operate(&self, w: &mut WriteCx<'_>, command: BrowserCommand) -> Result<Reply, BrowserError> {
        let mut live = self.live.lock().expect("browser mount");
        if live.closed {
            return Err(BrowserError::UnknownHandle);
        }
        let (reply, receive) = oneshot::channel();
        let (command, kind) = match command {
            BrowserCommand::Close { revision, human } => {
                live.authorize_revision(revision, human)?;
                live.close();
                w.set_if_changed(self.closed, true);
                let _ = reply.send(Ok(BrowserCommandReply::Ack));
                return Ok(receive);
            }
            BrowserCommand::Update(next) => {
                let changed_source = next.native_url != live.config.native_url
                    || next.profile != live.config.profile
                    || next.viewport != live.config.viewport;
                let released = live.update(next)?;
                if changed_source {
                    w.set_if_changed(self.source, live.config.clone());
                }
                let human = live.human_controlled();
                w.set_if_changed(self.controlled, human);
                if released {
                    send(
                        w,
                        &self.view_id,
                        &live.capability,
                        None,
                        BridgeCommand::Control { human: false },
                    )?;
                }
                let _ = reply.send(Ok(BrowserCommandReply::Ack));
                return Ok(receive);
            }
            BrowserCommand::Inspect { after } => {
                if live.nav.loading {
                    let _ = reply.send(Ok(BrowserCommandReply::View(Box::new(
                        live.page_view(Vec::new(), after),
                    ))));
                    return Ok(receive);
                }
                (BridgeCommand::Inspect, PendingKind::Inspect(after))
            }
            BrowserCommand::Act {
                op,
                revision,
                human,
            } => {
                live.authorize(revision, human)?;
                let op = Action::checked(op, &live.scope.origin)?;
                if let Action::Navigate { url } = &op
                    && !live.scope.allows(url)
                {
                    return Err(BrowserError::InvalidRequest(
                        "navigation leaves the authorized page scope".into(),
                    ));
                }
                if human {
                    live.take_control();
                    w.set_if_changed(self.controlled, true);
                }
                (
                    BridgeCommand::Act {
                        human,
                        operation: op,
                    },
                    PendingKind::Act { human },
                )
            }
            BrowserCommand::Upload {
                revision,
                human,
                reference,
                files,
            } => {
                if !human || matches!(live.config.target, BrowserTarget::HostPort { .. }) {
                    return Err(BrowserError::HumanControlled);
                }
                live.authorize(revision, true)?;
                let operation = Action::upload(reference, files)?;
                live.take_control();
                w.set_if_changed(self.controlled, true);
                (
                    BridgeCommand::Act {
                        human: true,
                        operation,
                    },
                    PendingKind::Act { human: true },
                )
            }
            BrowserCommand::Cite => {
                if live.nav.loading {
                    return Err(BrowserError::ClientUnavailable);
                }
                live.take_control();
                w.set_if_changed(self.controlled, true);
                (
                    BridgeCommand::Cite {
                        id: live
                            .next_request
                            .checked_add(1)
                            .ok_or(BrowserError::ClientUnavailable)?
                            .to_string(),
                    },
                    PendingKind::Cite,
                )
            }
        };
        if let Some(pending) = &live.pending {
            if !pending.reply.is_closed() {
                return Err(BrowserError::Driver(
                    "native browser is processing another request".into(),
                ));
            }
            if matches!(pending.kind, PendingKind::Cite) {
                send(
                    w,
                    &self.view_id,
                    &live.capability,
                    None,
                    BridgeCommand::CancelCite,
                )?;
            }
            live.pending = None;
        }
        live.next_request = live
            .next_request
            .checked_add(1)
            .ok_or(BrowserError::ClientUnavailable)?;
        let id = live.next_request.to_string();
        send(
            w,
            &self.view_id,
            &live.capability,
            Some(id.clone()),
            command,
        )?;
        live.pending = Some(Pending { id, kind, reply });
        Ok(receive)
    }
}

impl Live {
    fn human_controlled(&self) -> bool {
        self.human_veto
            || self.config.controller == BrowserOwner::Human
            || self.config.profile != BrowserProfile::Ephemeral
    }

    fn authorize(&self, revision: u64, human: bool) -> Result<(), BrowserError> {
        self.authorize_revision(revision, human)?;
        if self.nav.loading
            || !self
                .nav
                .url
                .as_deref()
                .is_some_and(|url| self.scope.allows(url))
        {
            return Err(BrowserError::ClientUnavailable);
        }
        Ok(())
    }

    fn authorize_revision(&self, revision: u64, human: bool) -> Result<(), BrowserError> {
        if self.config.revision != revision {
            return Err(BrowserError::StaleElement);
        }
        if !human && (self.human_controlled() || self.config.controller != self.config.created_by) {
            return Err(BrowserError::HumanControlled);
        }
        Ok(())
    }

    fn take_control(&mut self) {
        if self.human_controlled() {
            return;
        }
        self.human_veto = true;
        self.report_veto = true;
        self.dirty = true;
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.kind, PendingKind::Act { human: false }))
        {
            self.fail_pending(BrowserError::HumanControlled);
        }
    }

    fn update(&mut self, next: BrowserPane) -> Result<bool, BrowserError> {
        if next.handle != self.config.handle
            || next.created_by != self.config.created_by
            || self.config.revision.checked_add(1) != Some(next.revision)
            || !valid_authority(&next)
        {
            return Err(BrowserError::StaleElement);
        }
        next.profile.validate(BrowserLocation::Client)?;
        if let Some(viewport) = next.viewport {
            viewport.validate()?;
            if viewport.color_scheme.is_some() {
                return Err(transport::unavailable(
                    "native color scheme override is unavailable",
                ));
            }
        }
        let resolved = NativeUrl::parse(&next.native_url)?;
        let scope = NavigationScope::new(&next, &resolved)?;
        let new_source =
            next.native_url != self.config.native_url || next.profile != self.config.profile;
        if (new_source || next.viewport != self.config.viewport)
            && self.human_controlled()
            && next.controller != BrowserOwner::Human
        {
            return Err(BrowserError::HumanControlled);
        }
        let release =
            self.config.controller == BrowserOwner::Human && next.controller != BrowserOwner::Human;
        if next.controller == BrowserOwner::Human || release {
            self.human_veto = false;
            self.report_veto = false;
        }
        if new_source {
            self.fail_pending(BrowserError::StaleElement);
            self.capability = capability();
            self.scope = scope;
            self.page = None;
            self.raw_cursor = 0;
            self.nav = NavigationState {
                url: Some(resolved.url),
                loading: true,
                ..Default::default()
            };
        } else if self
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.kind, PendingKind::Act { .. }))
        {
            self.fail_pending(BrowserError::StaleElement);
        }
        self.config = next;
        self.dirty = true;
        Ok(release && !new_source)
    }

    fn close(&mut self) {
        self.closed = true;
        self.fail_pending(BrowserError::UnknownHandle);
    }

    fn fail_pending(&mut self, error: BrowserError) {
        if let Some(pending) = self.pending.take() {
            let _ = pending.reply.send(Err(error));
        }
    }

    fn authenticates(&self, capability: &str) -> Result<(), ModuleError> {
        if !self.closed && self.capability == capability {
            Ok(())
        } else {
            Err(ModuleError::PermissionDenied)
        }
    }

    fn presentation(&self) -> BrowserPresentation {
        BrowserPresentation {
            revision: self.config.revision,
            address: self
                .scope
                .project(
                    &self.config.target,
                    self.nav.url.as_deref().unwrap_or_default(),
                    true,
                )
                .into(),
            can_go_back: self.nav.can_go_back,
            can_go_forward: self.nav.can_go_forward,
            loading: self.nav.loading,
        }
    }

    fn state(&self) -> PageState {
        PageState {
            url: self.scope.project(
                &self.config.target,
                self.nav.url.as_deref().unwrap_or_default(),
                false,
            ),
            title: safe_label(self.nav.title.as_deref().unwrap_or_default()),
            loading: self.nav.loading,
            evaluation: None,
        }
    }

    fn page_view(
        &self,
        elements: Vec<octoii_core::browser::PageElement>,
        after: Option<u64>,
    ) -> PageView {
        PageView {
            state: self.state(),
            elements,
            diagnostics: self
                .diagnostics
                .iter()
                .filter(|entry| after.is_none_or(|cursor| entry.seq > cursor))
                .cloned()
                .collect(),
            cursor: self.cursor,
            screenshot: None,
        }
    }

    fn diagnostic(&mut self, kind: octoii_core::browser::BrowserDiagnosticKind, message: String) {
        self.cursor = self.cursor.saturating_add(1);
        if self.diagnostics.len() == MAX_DIAGNOSTICS {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(BrowserDiagnostic {
            seq: self.cursor,
            kind,
            message,
        });
    }

    fn ingest(&mut self, page: &str, diagnostics: &[RawDiagnostic]) -> Result<(), BrowserError> {
        if !valid_page(page)
            || diagnostics.len() > MAX_DIAGNOSTICS
            || diagnostics.first().is_some_and(|entry| entry.seq == 0)
            || diagnostics
                .windows(2)
                .any(|pair| pair[0].seq >= pair[1].seq)
        {
            return Err(bad_reply());
        }
        let same = self.page.as_deref() == Some(page);
        let cursor = if same { self.raw_cursor } else { 0 };
        let checked = diagnostics
            .iter()
            .filter(|entry| entry.seq > cursor)
            .map(|entry| Ok((entry.seq, entry.kind, entry.message()?)))
            .collect::<Result<Vec<_>, BrowserError>>()?;
        if !same {
            self.page = Some(page.into());
            self.raw_cursor = 0;
        }
        for (id, kind, message) in checked {
            self.raw_cursor = id;
            self.diagnostic(kind, message);
        }
        Ok(())
    }

    fn complete_cite(&mut self, payload: Picked) {
        if !self.pending.as_ref().is_some_and(|pending| {
            matches!(pending.kind, PendingKind::Cite) && pending.id == payload.id
        }) {
            return;
        }
        let Some(pending) = self.pending.take() else {
            return;
        };
        if pending.reply.is_closed() {
            return;
        }
        let result = payload.citation().and_then(|mut citation| {
            if self.nav.loading || self.page.as_ref().is_some_and(|page| page != &payload.page) {
                return Err(BrowserError::StaleElement);
            }
            self.ingest(&payload.page, &payload.diagnostics)?;
            citation.diagnostics = self.diagnostics.iter().rev().take(5).cloned().collect();
            citation.diagnostics.reverse();
            Ok(BrowserCommandReply::Cited(citation))
        });
        let _ = pending.reply.send(result);
    }

    fn event(&mut self, event: &WebViewEvent) {
        use octoii_core::browser::BrowserDiagnosticKind;

        if self.closed {
            return;
        }
        match event {
            WebViewEvent::Navigation(nav)
                if nav.url.as_ref().is_none_or(|url| self.scope.allows(url)) =>
            {
                if nav.loading && !self.nav.loading {
                    self.page = None;
                    self.raw_cursor = 0;
                    if self
                        .pending
                        .as_ref()
                        .is_some_and(|pending| matches!(pending.kind, PendingKind::Cite))
                    {
                        self.fail_pending(BrowserError::StaleElement);
                    }
                }
                self.dirty |= self.nav != *nav;
                self.nav = nav.clone();
            }
            WebViewEvent::Loaded { url }
                if url.as_ref().is_some_and(|url| self.scope.allows(url)) =>
            {
                self.nav.url.clone_from(url);
                self.nav.loading = false;
                self.dirty = true;
            }
            WebViewEvent::Failed { .. } => {
                self.nav.loading = false;
                self.page = None;
                self.dirty = true;
                self.diagnostic(
                    BrowserDiagnosticKind::RequestFailed,
                    "Page load failed".into(),
                );
                self.fail_pending(BrowserError::ClientUnavailable);
            }
            WebViewEvent::NavigationBlocked(request) if request.main_frame => {
                self.diagnostic(
                    BrowserDiagnosticKind::RequestFailed,
                    "Navigation was blocked by page scope".into(),
                );
            }
            WebViewEvent::JavaScript {
                request_id: Some(id),
                result,
            } => self.complete_script(id, result),
            _ => {}
        }
    }

    fn complete_script(&mut self, id: &str, value: &Result<serde_json::Value, ModuleError>) {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == id)
        {
            return;
        }
        let Ok(value) = value else {
            self.fail_pending(BrowserError::ClientUnavailable);
            return;
        };
        if !bounded_reply(value) {
            self.fail_pending(bad_reply());
            return;
        }
        let Ok(mut reply) = serde_json::from_value::<BridgeReply>(value.clone()) else {
            self.fail_pending(bad_reply());
            return;
        };
        let page = match reply.success() {
            Ok(page) => page.to_owned(),
            Err(error) => {
                self.fail_pending(error);
                return;
            }
        };
        if let Err(error) = self.ingest(&page, &reply.diagnostics) {
            self.fail_pending(error);
            return;
        }
        let Some(pending) = self.pending.take() else {
            return;
        };
        let result = match pending.kind {
            PendingKind::Inspect(after) => reply.take_elements().map(|elements| {
                BrowserCommandReply::View(Box::new(self.page_view(elements, after)))
            }),
            PendingKind::Act { human: false } if self.human_controlled() => {
                Err(BrowserError::HumanControlled)
            }
            PendingKind::Act { .. } => Ok(BrowserCommandReply::State(self.state())),
            PendingKind::Cite => {
                self.pending = Some(pending);
                return;
            }
        };
        let _ = pending.reply.send(result);
    }
}

fn bounded_reply(value: &serde_json::Value) -> bool {
    fn visit(value: &serde_json::Value, remaining: &mut usize, depth: u8) -> bool {
        let Some(next) = remaining.checked_sub(1) else {
            return false;
        };
        *remaining = next;
        if depth > 8 {
            return false;
        }
        match value {
            serde_json::Value::String(value) => value.len() <= 1024,
            serde_json::Value::Array(values) => {
                values.len() <= transport::MAX_ELEMENTS
                    && values
                        .iter()
                        .all(|value| visit(value, remaining, depth + 1))
            }
            serde_json::Value::Object(values) => {
                values.len() <= 12
                    && values
                        .iter()
                        .all(|(key, value)| key.len() <= 32 && visit(value, remaining, depth + 1))
            }
            _ => true,
        }
    }
    visit(value, &mut 2304, 0)
}

fn send(
    w: &mut WriteCx<'_>,
    view: &str,
    capability: &str,
    request_id: Option<String>,
    command: BridgeCommand,
) -> Result<(), BrowserError> {
    let args = serde_json::to_string(&command).map_err(|_| bad_reply())?;
    // Directly call the immutable native entry point. The pinned page-world
    // `octara.handle` registry allows the page to replace its handlers.
    let script = format!(
        "window.__octoiiBrowserDispatch({},{args})",
        serde_json::json!(capability)
    );
    if webview::send(w, view, WebViewCommand::Evaluate { script, request_id }) {
        Ok(())
    } else {
        Err(BrowserError::ClientUnavailable)
    }
}

fn capability() -> String {
    let mut random = [0u8; 16];
    // SAFETY: The system RNG fills the given writable buffer synchronously.
    unsafe { libc::arc4random_buf(random.as_mut_ptr().cast(), random.len()) };
    format!("{:032x}", u128::from_ne_bytes(random))
}

fn valid_authority(config: &BrowserPane) -> bool {
    match config.controller {
        BrowserOwner::Human => true,
        BrowserOwner::Proc(_) => {
            config.controller == config.created_by && config.profile == BrowserProfile::Ephemeral
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VetoPayload {
    capability: String,
}

struct LocalVeto;
impl RpcMethod for LocalVeto {
    const NAME: &'static str = "octoii.browser.veto";
    type Input = VetoPayload;
    type Output = ();
}

struct LocalCite;
impl RpcMethod for LocalCite {
    const NAME: &'static str = "octoii.browser.cite";
    type Input = Picked;
    type Output = ();
}

#[derive(PartialEq)]
struct ProfileKey(BrowserProfile);

impl std::fmt::Display for ProfileKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("browser-profile")
    }
}

fn native_profile(profile: &BrowserProfile, host: Option<HostId>) -> WebViewProfile {
    match profile {
        BrowserProfile::Ephemeral => WebViewProfile::Ephemeral,
        BrowserProfile::Persistent(name) => {
            let owner = host.map_or_else(|| "fixture".into(), |host| host.to_string());
            WebViewProfile::Persistent(format!("octoii:{owner}:{name}"))
        }
    }
}

fn view_props(config: &BrowserPane, live: Arc<Mutex<Live>>, host: Option<HostId>) -> WebViewProps {
    let (scope, capability) = {
        let live = live.lock().expect("browser mount");
        (live.scope.clone(), live.capability.clone())
    };
    let profile = native_profile(&config.profile, host);
    let sandbox = WebViewSandboxPolicy::restrict_to([scope.origin.as_str()])
        .expect("validated HTTP origin")
        .allow_eval(true); // Only the fixed, typed controller carrier uses this capability.
    let source = BRIDGE.replace(
        "__OCTOII_BROWSER_CAPABILITY__",
        &serde_json::json!(capability).to_string(),
    );
    WebViewProps::url(config.native_url.clone())
        .profile(profile)
        .sandbox(sandbox)
        .trust_origin(&scope.origin)
        .with_script(WebViewScript {
            source: source.into(),
            injection_time: ScriptInjectionTime::DocumentStart,
            main_frame_only: true,
        })
        .on_navigation(move |request| {
            if request.main_frame && !request.new_window && scope.allows(&request.url) {
                NavigationDecision::Allow
            } else {
                NavigationDecision::Cancel
            }
        })
        .on_rpc::<LocalVeto>({
            let live = live.clone();
            move |payload| {
                let mut live = live.lock().map_err(|_| ModuleError::Unavailable)?;
                live.authenticates(&payload.capability)?;
                live.take_control();
                Ok(())
            }
        })
        .on_rpc::<LocalCite>({
            let live = live.clone();
            move |payload| {
                let mut live = live.lock().map_err(|_| ModuleError::Unavailable)?;
                live.authenticates(&payload.capability)?;
                live.complete_cite(payload);
                Ok(())
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_inspect::HeadlessDriver;
    use octoii_core::{ProcId, ProcInstance, SessionId, browser::BrowserOp};

    fn example() -> (PaneRef, BrowserPane) {
        let session = SessionId([1; 16]);
        let handle = BrowserHandle {
            session,
            id: [2; 16],
        };
        let owner = ProcInstance {
            proc_id: ProcId([3; 16]),
            instance_gen: 4,
        };
        let pane = serde_json::from_value(serde_json::json!({
            "block": { "session_id": session, "id": octoii_core::BlockId([5; 16]) },
            "kind": BlockKind::Browser(handle), "owner": owner, "recorded": null,
            "source_cursor": { "volume": vec![1; 16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![2;32] },
        })).unwrap();
        let config = BrowserPane {
            handle,
            native_url: "https://example.test/".into(),
            target: BrowserTarget::Url("https://example.test/".into()),
            profile: BrowserProfile::Ephemeral,
            viewport: None,
            created_by: BrowserOwner::Proc(owner),
            controller: BrowserOwner::Proc(owner),
            revision: 1,
            capture: false,
        };
        (pane, config)
    }

    #[test]
    fn host_port_scope_requires_the_exact_lease_without_disclosing_it() {
        let (_, mut config) = example();
        let token = "a".repeat(64);
        config.native_url = format!("http://127.0.0.1:5123/{token}/docs?private=1");
        config.target = BrowserTarget::HostPort {
            host: HostId([3; 32]),
            port: 8080,
            path: "/docs".into(),
        };
        let resolved = NativeUrl::parse(&config.native_url).unwrap();
        let scope = NavigationScope::new(&config, &resolved).unwrap();
        assert!(scope.allows(&config.native_url));
        assert!(!scope.allows("http://127.0.0.1:5123/other"));
        assert!(!scope.allows(&format!("http://127.0.0.1:5123/{token}/../outside")));
        for private in [false, true] {
            let address = scope.project(&config.target, &config.native_url, private);
            assert!(address.starts_with("hostport://"));
            assert!(address.ends_with(":8080/docs"));
            assert!(!address.contains(&token));
            assert!(!address.contains("127.0.0.1"));
        }
    }

    #[test]
    fn named_webkit_stores_are_stable_only_within_the_same_octoii_host() {
        let first = BrowserMount::for_host(HostId([1; 32]));
        let same = BrowserMount::for_host(HostId([1; 32]));
        let other = BrowserMount::for_host(HostId([2; 32]));
        let name = BrowserProfile::Persistent("work".into());
        assert_eq!(
            native_profile(&name, first.host),
            native_profile(&name, same.host)
        );
        assert_ne!(
            native_profile(&name, first.host),
            native_profile(&name, other.host)
        );
        assert_ne!(
            native_profile(&name, first.host),
            native_profile(&name, None)
        );
        assert_eq!(
            native_profile(&BrowserProfile::Ephemeral, first.host),
            WebViewProfile::Ephemeral
        );
    }

    #[test]
    fn mounted_bridge_is_main_frame_only_and_local_takeover_vetoes_agent_work() {
        let (pane, config) = example();
        let mount = BrowserMount::default();
        let (module, control) = webview::mock_with_control();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(
                octara::AppDefinition::new()
                    .window(octara::WindowDefinition::new(Default::default(), {
                        let (mount, pane) = (mount.clone(), pane.clone());
                        move |b| mount.view(b, &pane, &config)
                    }))
                    .with_module(module),
            )
            .unwrap()[0];
        let scripts = control.take_script_injections();
        assert_eq!(scripts.len(), 1);
        assert!(scripts[0].1.main_frame_only);
        assert_eq!(
            scripts[0].1.injection_time,
            ScriptInjectionTime::DocumentStart
        );
        assert!(scripts[0].1.source.contains("__octoiiBrowserDispatch"));
        let act = |revision| BrowserCommand::Act {
            op: BrowserOp::Reload,
            revision,
            human: false,
        };
        assert!(matches!(
            mount.operate(driver.app_mut(), window, &pane, act(2)),
            Err(BrowserError::StaleElement)
        ));
        assert!(mount.take_control(window, &pane));
        assert_eq!(mount.take_takeovers(window).len(), 1);
        assert!(mount.take_takeovers(window).is_empty());
        assert!(matches!(
            mount.operate(driver.app_mut(), window, &pane, act(1)),
            Err(BrowserError::HumanControlled)
        ));
        let mut foreign = pane.clone();
        foreign.owner.instance_gen += 1;
        assert!(matches!(
            mount.operate(
                driver.app_mut(),
                window,
                &foreign,
                BrowserCommand::Close {
                    revision: 1,
                    human: true
                }
            ),
            Err(BrowserError::UnknownHandle)
        ));
        assert!(matches!(
            mount.operate(
                driver.app_mut(),
                window,
                &pane,
                BrowserCommand::Close {
                    revision: 1,
                    human: false
                }
            ),
            Err(BrowserError::HumanControlled)
        ));
        assert!(matches!(
            mount.operate(
                driver.app_mut(),
                window,
                &pane,
                BrowserCommand::Close {
                    revision: 2,
                    human: true
                }
            ),
            Err(BrowserError::StaleElement)
        ));
        let mounted = mount.get(window, &pane).unwrap();
        let mut next = {
            let mut live = mounted.live.lock().unwrap();
            live.nav.loading = true;
            live.config.clone()
        };
        next.viewport = Some(octoii_core::browser::BrowserViewport {
            width: 300,
            height: 400,
            color_scheme: None,
        });
        next.revision = 2;
        assert!(matches!(
            mount.operate(
                driver.app_mut(),
                window,
                &pane,
                BrowserCommand::Update(next)
            ),
            Err(BrowserError::HumanControlled)
        ));
        let mut receipt = mount
            .operate(
                driver.app_mut(),
                window,
                &pane,
                BrowserCommand::Close {
                    revision: 1,
                    human: true,
                },
            )
            .unwrap();
        assert!(matches!(
            receipt.try_recv(),
            Ok(Ok(BrowserCommandReply::Ack))
        ));
    }
}
