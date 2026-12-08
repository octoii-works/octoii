//! Host-owned Browser lifetimes and their origin Gate.

mod peer;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use octoii_core::{
    ArtifactPointer, CallerPrincipal, GateError, HostId, Operation, SessionId, WorkspaceId,
    browser::{
        BrowserError, BrowserHandle, BrowserInfo, BrowserLocation, BrowserOp, BrowserOwner,
        BrowserProfile, BrowserReply, BrowserRequest, BrowserTarget, BrowserViewport,
        ObserveOptions, PageState, PageView, normalize_http_url,
    },
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, watch},
    time::timeout,
};

use super::{ProcManager, Result, State, host_chrome::Chrome};
use crate::rpc::window::browser_projection;

pub(crate) use peer::HOST_BROWSER_TAG;

const MAX_HANDLES: usize = 8;
const OPEN_LIMIT: Duration = Duration::from_secs(15);
const ACTION_LIMIT: Duration = Duration::from_secs(12);
const IDLE_LIMIT_MS: u64 = 180_000;
const LEASE_LIMIT_MS: u64 = 900_000;
const EVAL_LIMIT_MS: u64 = 60_000;

pub(crate) struct HostBrowsers {
    rows: RefCell<BTreeMap<BrowserHandle, Rc<Row>>>,
    inbound: Rc<RefCell<BTreeSet<(HostId, BrowserHandle)>>>,
    permits: Arc<Semaphore>,
}

impl Default for HostBrowsers {
    fn default() -> Self {
        Self {
            rows: RefCell::new(BTreeMap::new()),
            inbound: Default::default(),
            permits: Arc::new(Semaphore::new(MAX_HANDLES)),
        }
    }
}

impl HostBrowsers {
    pub(crate) fn contains(&self, handle: BrowserHandle) -> bool {
        self.rows.borrow().contains_key(&handle)
    }

    fn permit(&self) -> Result<OwnedSemaphorePermit> {
        self.permits.clone().try_acquire_owned().map_err(|_| {
            GateError::Browser(BrowserError::InvalidRequest(
                "Host browser limit reached".into(),
            ))
            .into()
        })
    }

    fn row(&self, handle: BrowserHandle) -> Result<Rc<Row>> {
        self.rows.borrow().get(&handle).cloned().ok_or_else(unknown)
    }

    fn remove(&self, row: &Row) {
        self.rows.borrow_mut().remove(&row.scope.handle);
        row.cancel.send_replace(true);
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
struct Scope {
    executor: HostId,
    handle: BrowserHandle,
    workspace: WorkspaceId,
    generation: u64,
    owner: BrowserOwner,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Capture {
    pointer: ArtifactPointer,
    width: u32,
    height: u32,
}

struct Row {
    scope: Scope,
    private: Mutex<Browser>,
    used_at: Cell<u64>,
    expires_at_ms: u64,
    cancel: watch::Sender<bool>,
    _permit: OwnedSemaphorePermit,
}

impl Row {
    fn expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms <= now_ms || now_ms.saturating_sub(self.used_at.get()) >= IDLE_LIMIT_MS
    }
}

struct Browser {
    target: BrowserTarget,
    controller: BrowserOwner,
    state: PageState,
    eval: Option<([u8; 32], u64)>,
    engine: Engine,
}

enum Engine {
    Local(Box<Chrome>),
    Peer(peer::RemoteChrome),
    Closed,
}

impl Engine {
    fn live(&self) -> bool {
        match self {
            Self::Local(_) => true,
            Self::Peer(peer) => peer.live(),
            Self::Closed => false,
        }
    }
}

impl ProcManager {
    pub(crate) async fn host_browser(
        &self,
        principal: &CallerPrincipal,
        request: BrowserRequest,
    ) -> Result<BrowserReply> {
        request.validate().map_err(GateError::Browser)?;
        let request = match request {
            BrowserRequest::Open {
                session,
                location: BrowserLocation::Host(executor),
                target,
                profile: BrowserProfile::Ephemeral,
                viewport,
            } => {
                let session = match session {
                    Some(session) => session,
                    None => match principal.proc_claims() {
                        Some(claims) => claims.session,
                        None => self
                            .browser_default_session()
                            .await
                            .ok_or(GateError::UnknownSession)?,
                    },
                };
                return self
                    .open_host_browser(principal, session, executor, target, viewport)
                    .await;
            }
            BrowserRequest::List { session } => {
                return self.list_host_browsers(principal, session).await;
            }
            request => request,
        };
        let handle = match &request {
            BrowserRequest::Observe { handle, .. }
            | BrowserRequest::Act { handle, .. }
            | BrowserRequest::Close { handle }
            | BrowserRequest::TakeControl { handle }
            | BrowserRequest::Release { handle }
            | BrowserRequest::ApproveEval { handle, .. } => *handle,
            BrowserRequest::SetProfile { .. } => {
                return Err(BrowserError::InvalidRequest(
                    "Host browsers use ephemeral profiles".into(),
                )
                .into_gate());
            }
            _ => return Err(BrowserError::HostUnsupported.into_gate()),
        };
        let row = self.host_browsers.row(handle)?;
        let mut cancelled = row.cancel.subscribe();
        if *cancelled.borrow() || row.expired(self.now()) {
            return Err(unknown());
        }
        let closing = matches!(&request, BrowserRequest::Close { .. });
        let operation = match &request {
            BrowserRequest::Observe { .. } => {
                Operation::BrowserRead(handle.session, row.scope.owner)
            }
            BrowserRequest::Act { .. } => Operation::BrowserAct(handle.session, row.scope.owner),
            BrowserRequest::Close { .. } if !principal.is_human() => {
                Operation::BrowserAct(handle.session, row.scope.owner)
            }
            BrowserRequest::ApproveEval { .. } => Operation::BrowserEval(handle.session),
            _ => Operation::BrowserManage(handle.session),
        };
        self.authorize_host_browser(principal, row.scope, operation)
            .await?;
        let mut browser = match row.private.try_lock() {
            Ok(browser) => browser,
            Err(_) if closing && principal.is_human() => {
                self.host_browsers.remove(&row);
                return Ok(BrowserReply::Ack);
            }
            Err(_) => return Err(BrowserError::Driver("Host browser is busy".into()).into_gate()),
        };
        let run = async {
            self.authorize_host_browser(principal, row.scope, operation)
                .await?;
            if !browser.engine.live() || row.expired(self.now()) {
                return Err(unknown());
            }
            if !principal.is_human()
                && matches!(
                    &request,
                    BrowserRequest::Act { .. } | BrowserRequest::Close { .. }
                )
                && browser.controller != row.scope.owner
            {
                return Err(BrowserError::HumanControlled.into_gate());
            }
            row.used_at.set(self.now());
            match request {
                BrowserRequest::Observe { opts, .. } => {
                    let view = self
                        .observe_host(principal, row.scope, &mut browser, opts)
                        .await?;
                    Ok(BrowserReply::Observed(view))
                }
                BrowserRequest::Act {
                    op: BrowserOp::Eval { expr },
                    ..
                } => {
                    self.authorize_host_browser(
                        principal,
                        row.scope,
                        Operation::BrowserEval(handle.session),
                    )
                    .await?;
                    let digest = handle.eval_digest(&expr);
                    if !browser
                        .eval
                        .take()
                        .is_some_and(|(approved, until)| approved == digest && until > self.now())
                    {
                        return Err(BrowserError::EvalApprovalRequired { digest }.into_gate());
                    }
                    let view = self
                        .observe_host(
                            principal,
                            row.scope,
                            &mut browser,
                            ObserveOptions::default(),
                        )
                        .await?;
                    browser_projection::evaluate(view, &expr).map(BrowserReply::Acted)
                }
                BrowserRequest::Act { op, .. } => {
                    if principal.is_human() {
                        browser.controller = BrowserOwner::Human;
                    }
                    browser.eval = None;
                    self.act_host(principal, row.scope, &mut browser, op)
                        .await
                        .map(BrowserReply::Acted)
                }
                BrowserRequest::Close { .. } => {
                    match std::mem::replace(&mut browser.engine, Engine::Closed) {
                        Engine::Local(chrome) => {
                            chrome.close().await.map_err(BrowserFailure::into_gate)?
                        }
                        Engine::Peer(mut peer) => peer.close().await?,
                        Engine::Closed => return Err(unknown()),
                    }
                    Ok(BrowserReply::Ack)
                }
                BrowserRequest::TakeControl { .. } | BrowserRequest::Release { .. } => {
                    browser.controller = if matches!(request, BrowserRequest::TakeControl { .. }) {
                        BrowserOwner::Human
                    } else {
                        row.scope.owner
                    };
                    browser.eval = None;
                    Ok(BrowserReply::Ack)
                }
                BrowserRequest::ApproveEval { digest, .. } => {
                    browser.eval = Some((digest, self.now().saturating_add(EVAL_LIMIT_MS)));
                    Ok(BrowserReply::Ack)
                }
                _ => unreachable!("Host browser request selected above"),
            }
        };
        let result = tokio::select! {
            result = timeout(ACTION_LIMIT, run) => match result {
                Ok(result) => result,
                Err(_) => {
                    self.host_browsers.remove(&row);
                    return Err(BrowserError::Driver("Host browser operation timed out".into()).into_gate());
                }
            },
            _ = cancelled.changed() => return Err(unknown()),
        };
        if !browser.engine.live() {
            self.host_browsers.remove(&row);
        }
        result
    }

    async fn open_host_browser(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        executor: HostId,
        target: BrowserTarget,
        viewport: Option<BrowserViewport>,
    ) -> Result<BrowserReply> {
        let owner = if principal.is_human() {
            BrowserOwner::Human
        } else {
            BrowserOwner::Proc(
                principal
                    .proc_claims()
                    .ok_or(GateError::Unauthorized)?
                    .instance,
            )
        };
        let (local, scope) = {
            let state = self.state.lock().await;
            state
                .kernel
                .authorize(principal, Operation::BrowserOpen(session), self.now())?;
            let workspace = state
                .kernel
                .session(session)
                .ok_or(GateError::UnknownSession)?
                .workspace;
            let scope = Scope {
                executor,
                handle: BrowserHandle {
                    session,
                    id: rand::random(),
                },
                workspace,
                generation: state.checkout_generation(session)?,
                owner,
            };
            (state.kernel.host(), scope)
        };
        let permit = self.host_browsers.permit()?;
        let engine = if executor == local {
            let url = target_url(executor, &target)?;
            timeout(OPEN_LIMIT, Chrome::open(&url, viewport))
                .await
                .map_err(|_| unavailable())?
                .map(|chrome| Engine::Local(Box::new(chrome)))
                .map_err(BrowserFailure::into_gate)?
        } else {
            Engine::Peer(
                peer::RemoteChrome::open(
                    self.exec_endpoint().ok_or(GateError::UnknownHost)?,
                    scope,
                    target.clone(),
                    viewport,
                )
                .await?,
            )
        };
        self.authorize_host_browser(principal, scope, Operation::BrowserOpen(session))
            .await?;
        let state = browser_projection::safe_state(
            PageState {
                loading: true,
                ..PageState::default()
            },
            &target,
        );
        let (cancel, _) = watch::channel(false);
        let now_ms = self.now();
        let row = Rc::new(Row {
            scope,
            private: Mutex::new(Browser {
                target,
                controller: owner,
                state,
                eval: None,
                engine,
            }),
            used_at: Cell::new(now_ms),
            expires_at_ms: now_ms.saturating_add(LEASE_LIMIT_MS),
            cancel,
            _permit: permit,
        });
        let mut rows = self.host_browsers.rows.borrow_mut();
        if rows.contains_key(&scope.handle) {
            return Err(GateError::AlreadyExists.into());
        }
        rows.insert(scope.handle, row);
        Ok(BrowserReply::Opened(scope.handle))
    }

    async fn observe_host(
        &self,
        principal: &CallerPrincipal,
        scope: Scope,
        browser: &mut Browser,
        opts: ObserveOptions,
    ) -> Result<Box<PageView>> {
        let session = scope.handle.session;
        let operation = Operation::BrowserRead(session, scope.owner);
        self.authorize_host_browser(principal, scope, operation)
            .await?;
        if opts.screenshot {
            self.authorize_host_browser(
                principal,
                scope,
                Operation::BrowserCapture(session, scope.owner),
            )
            .await?;
        }
        let (mut view, capture): (Box<PageView>, Option<Capture>) = match &mut browser.engine {
            Engine::Local(chrome) => {
                let view = Box::new(
                    chrome
                        .observe(opts.after)
                        .await
                        .map_err(BrowserFailure::into_gate)?,
                );
                let capture = if opts.screenshot {
                    let png = chrome
                        .screenshot()
                        .await
                        .map_err(BrowserFailure::into_gate)?;
                    self.authorize_host_browser(
                        principal,
                        scope,
                        Operation::BrowserCapture(session, scope.owner),
                    )
                    .await?;
                    let pointer = self.cache_local_host_browser_capture(&png).await?;
                    Some(Capture {
                        pointer,
                        width: png.width,
                        height: png.height,
                    })
                } else {
                    None
                };
                (view, capture)
            }
            Engine::Peer(peer) => peer.observe(opts).await?,
            Engine::Closed => return Err(unknown()),
        };
        let observed = sanitize_host_view(&mut view, &browser.target);
        self.authorize_host_browser(principal, scope, operation)
            .await?;
        view.screenshot = match (capture, opts.screenshot, observed) {
            (Some(capture), true, Some(target)) if capture.pointer.origin == scope.executor => {
                Some(
                    self.record_host_browser_capture(
                        principal,
                        scope.handle,
                        scope.owner,
                        &target,
                        (capture.width, capture.height),
                        capture.pointer,
                    )
                    .await?,
                )
            }
            (None, false, _) => None,
            _ => return Err(BrowserError::CaptureUnavailable.into_gate()),
        };
        browser.state = view.state.clone();
        Ok(view)
    }

    async fn act_host(
        &self,
        principal: &CallerPrincipal,
        scope: Scope,
        browser: &mut Browser,
        op: BrowserOp,
    ) -> Result<PageState> {
        let next = match &op {
            BrowserOp::Navigate { target } => Some(target.clone()),
            _ => None,
        };
        let operation = Operation::BrowserAct(scope.handle.session, scope.owner);
        self.authorize_host_browser(principal, scope, operation)
            .await?;
        if matches!(&op, BrowserOp::Upload { .. }) {
            self.authorize_host_browser(
                principal,
                scope,
                Operation::BrowserManage(scope.handle.session),
            )
            .await?;
        }
        let result = match &mut browser.engine {
            Engine::Local(chrome) => match op {
                BrowserOp::Upload { target, paths } => {
                    let files = self
                        .browser_upload(principal, scope.handle.session, &paths)
                        .await?;
                    self.authorize_host_browser(principal, scope, operation)
                        .await?;
                    chrome
                        .upload(&target, files)
                        .await
                        .map_err(BrowserFailure::into_gate)?
                }
                op => chrome
                    .act(engine_action(scope.executor, op)?)
                    .await
                    .map_err(BrowserFailure::into_gate)?,
            },
            Engine::Peer(peer) => peer.act(op).await?,
            Engine::Closed => return Err(unknown()),
        };
        self.authorize_host_browser(principal, scope, operation)
            .await?;
        if let Some(target) = next {
            browser.target = target;
        }
        browser.state = project_host_state(result, &browser.target);
        Ok(browser.state.clone())
    }

    async fn authorize_host_browser(
        &self,
        principal: &CallerPrincipal,
        scope: Scope,
        operation: Operation,
    ) -> Result<()> {
        let state = self.state.lock().await;
        state.kernel.authorize(principal, operation, self.now())?;
        if !live_scope(&state, scope) {
            return Err(unknown());
        }
        Ok(())
    }

    async fn list_host_browsers(
        &self,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
    ) -> Result<BrowserReply> {
        if let Some(session) = session {
            self.browser_authorize(principal, Operation::BrowserList(session))
                .await?;
        }
        self.reap_host_browsers().await;
        let rows: Vec<_> = self.host_browsers.rows.borrow().values().cloned().collect();
        let mut entries = Vec::new();
        for row in rows {
            let scope = row.scope;
            let handle = scope.handle;
            if session.is_some_and(|session| session != handle.session)
                || self
                    .authorize_host_browser(
                        principal,
                        scope,
                        Operation::BrowserRead(handle.session, scope.owner),
                    )
                    .await
                    .is_err()
            {
                continue;
            }
            if let Ok(browser) = row.private.try_lock() {
                entries.push(BrowserInfo {
                    handle,
                    location: BrowserLocation::Host(scope.executor),
                    target: browser_projection::safe_target(&browser.target),
                    profile: BrowserProfile::Ephemeral,
                    created_by: scope.owner,
                    controlled_by: browser.controller,
                    state: browser.state.clone(),
                });
            }
        }
        Ok(BrowserReply::Listed(entries))
    }

    pub(super) async fn reap_host_browsers(&self) {
        let rows: Vec<_> = self.host_browsers.rows.borrow().values().cloned().collect();
        if rows.is_empty() {
            return;
        }
        let state = self.state.lock().await;
        for row in rows {
            if row.expired(self.now())
                || !live_scope(&state, row.scope)
                || row
                    .private
                    .try_lock()
                    .is_ok_and(|browser| !browser.engine.live())
            {
                self.host_browsers.remove(&row);
            }
        }
    }
}

fn live_scope(state: &State, scope: Scope) -> bool {
    let session = scope.handle.session;
    state
        .kernel
        .session(session)
        .is_some_and(|record| record.workspace == scope.workspace)
        && state
            .checkout_generation(session)
            .is_ok_and(|generation| generation == scope.generation)
        && match scope.owner {
            BrowserOwner::Human => true,
            BrowserOwner::Proc(instance) => state.kernel.proc(instance).is_ok_and(|record| {
                record.session_id == session
                    && record.state.accepts_input()
                    && !state.kernel.is_stopping(instance)
            }),
        }
}

fn target_url(executor: HostId, target: &BrowserTarget) -> Result<String> {
    target.validate().map_err(BrowserFailure::into_gate)?;
    match target {
        BrowserTarget::Url(url) => normalize_http_url(url).map_err(BrowserFailure::into_gate),
        BrowserTarget::HostPort { host, port, path } if *host == executor => {
            Ok(format!("http://127.0.0.1:{port}{path}"))
        }
        _ => Err(GateError::Unauthorized.into()),
    }
}

fn observed_target(configured: &BrowserTarget, observed: &str) -> Option<BrowserTarget> {
    let url = url::Url::parse(observed).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let target = match configured {
        BrowserTarget::Url(_) if matches!(url.scheme(), "http" | "https") => {
            BrowserTarget::Url(observed.into())
        }
        BrowserTarget::HostPort { host, port, .. }
            if url.port_or_known_default() == Some(*port)
                && (url.scheme() == "http" && url.host_str() == Some("127.0.0.1")
                    || url.scheme() == "hostport"
                        && url
                            .host_str()
                            .and_then(|current| current.parse::<HostId>().ok())
                            == Some(*host)) =>
        {
            BrowserTarget::HostPort {
                host: *host,
                port: *port,
                path: url.path().into(),
            }
        }
        _ => return None,
    };
    let target = browser_projection::safe_target(&target);
    target.validate().ok()?;
    Some(target)
}

fn sanitize_host_view(view: &mut PageView, configured: &BrowserTarget) -> Option<BrowserTarget> {
    let observed = observed_target(configured, &view.state.url);
    browser_projection::sanitize_view(view, observed.as_ref().unwrap_or(configured));
    observed
}

fn project_host_state(state: PageState, configured: &BrowserTarget) -> PageState {
    let observed = observed_target(configured, &state.url);
    browser_projection::safe_state(state, observed.as_ref().unwrap_or(configured))
}

fn engine_action(executor: HostId, op: BrowserOp) -> Result<BrowserOp> {
    match op {
        BrowserOp::Navigate { target } => Ok(BrowserOp::Navigate {
            target: BrowserTarget::Url(target_url(executor, &target)?),
        }),
        BrowserOp::Eval { .. } | BrowserOp::Upload { .. } => Err(GateError::Unauthorized.into()),
        op => Ok(op),
    }
}

trait BrowserFailure {
    fn into_gate(self) -> octoii_client::rpc::RpcError;
}

impl BrowserFailure for BrowserError {
    fn into_gate(self) -> octoii_client::rpc::RpcError {
        GateError::Browser(self).into()
    }
}

fn unavailable() -> octoii_client::rpc::RpcError {
    BrowserError::HostUnsupported.into_gate()
}

fn unknown() -> octoii_client::rpc::RpcError {
    BrowserError::UnknownHandle.into_gate()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_target_tracks_the_observed_document_within_authenticated_scope() {
        let host = HostId([0x91; 32]);
        let assigned = BrowserTarget::HostPort {
            host,
            port: 3000,
            path: "/start".into(),
        };
        let actual = BrowserTarget::HostPort {
            host,
            port: 3000,
            path: "/observed".into(),
        };
        for location in [
            "http://127.0.0.1:3000/observed?credential=temporary#frame".to_owned(),
            format!("hostport://{host}:3000/observed"),
        ] {
            assert_eq!(observed_target(&assigned, &location), Some(actual.clone()));
        }
        assert_eq!(
            observed_target(&assigned, "http://127.0.0.1:3001/other"),
            None
        );
        assert_eq!(
            observed_target(&assigned, "http://192.0.2.2:3000/other"),
            None
        );
        let assigned = BrowserTarget::Url("https://example.test/start".into());
        assert_eq!(
            observed_target(
                &assigned,
                "https://example.test/observed?credential=temporary#frame"
            ),
            Some(BrowserTarget::Url("https://example.test/observed".into()))
        );
    }
}
