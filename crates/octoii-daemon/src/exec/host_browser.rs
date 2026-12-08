//! Host-owned Browser lifetimes and their origin Gate.

mod peer;

use std::{cell::Cell, collections::BTreeSet, rc::Rc, time::Duration};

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
    sync::{Mutex, OwnedSemaphorePermit, watch},
    time::timeout,
};

use super::{ExecContext, ProcManager, Result, host_chrome::Chrome};
use crate::{
    browser::{
        EvalApproval, HostBrowserMode, projection as browser_projection, unknown_browser as unknown,
    },
    error::DaemonError,
};

#[cfg(test)]
use browser_projection::observed_target;
use browser_projection::{project_host_state, sanitize_host_view};

pub(crate) use peer::HOST_BROWSER_TAG;

const OPEN_LIMIT: Duration = Duration::from_secs(15);
const ACTION_LIMIT: Duration = Duration::from_secs(12);
const IDLE_LIMIT_MS: u64 = 180_000;
const LEASE_LIMIT_MS: u64 = 900_000;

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

pub(crate) struct Row {
    scope: Scope,
    private: Mutex<Browser>,
    used_at: Cell<u64>,
    expires_at_ms: u64,
    cancel: watch::Sender<bool>,
    _permit: OwnedSemaphorePermit,
}

impl Row {
    pub(crate) fn handle(&self) -> BrowserHandle {
        self.scope.handle
    }

    pub(crate) fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    fn expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms <= now_ms || now_ms.saturating_sub(self.used_at.get()) >= IDLE_LIMIT_MS
    }
}

struct Browser {
    target: BrowserTarget,
    controller: BrowserOwner,
    state: PageState,
    eval: Option<EvalApproval>,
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
    pub(crate) async fn host_browser_request(
        &self,
        principal: &CallerPrincipal,
        row: Rc<Row>,
        request: BrowserRequest,
    ) -> Result<BrowserReply> {
        if matches!(request, BrowserRequest::SetProfile { .. }) {
            return Err(BrowserError::InvalidRequest(
                "Host browsers use ephemeral profiles".into(),
            )
            .into());
        }
        let handle = row.handle();
        let mut cancelled = row.cancel.subscribe();
        if *cancelled.borrow() || row.expired(self.browsers.now()) {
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
                self.browsers.remove_host(&row);
                return Ok(BrowserReply::Ack);
            }
            Err(_) => return Err(BrowserError::Driver("Host browser is busy".into()).into()),
        };
        let run = async {
            self.authorize_host_browser(principal, row.scope, operation)
                .await?;
            if !browser.engine.live() || row.expired(self.browsers.now()) {
                return Err(unknown());
            }
            if !principal.is_human()
                && matches!(
                    &request,
                    BrowserRequest::Act { .. } | BrowserRequest::Close { .. }
                )
                && browser.controller != row.scope.owner
            {
                return Err(BrowserError::HumanControlled.into());
            }
            row.used_at.set(self.browsers.now());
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
                        .is_some_and(|approval| approval.valid(digest, self.browsers.now(), None))
                    {
                        return Err(BrowserError::EvalApprovalRequired { digest }.into());
                    }
                    let view = self
                        .observe_host(
                            principal,
                            row.scope,
                            &mut browser,
                            ObserveOptions::default(),
                        )
                        .await?;
                    let state = self.browsers.evaluate(view, expr).await?;
                    for operation in [
                        operation,
                        Operation::BrowserEval(handle.session),
                        Operation::BrowserRead(handle.session, row.scope.owner),
                    ] {
                        self.authorize_host_browser(principal, row.scope, operation)
                            .await?;
                    }
                    if !browser.engine.live() || row.expired(self.browsers.now()) {
                        return Err(unknown());
                    }
                    Ok(BrowserReply::Acted(state))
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
                        Engine::Local(chrome) => chrome.close().await.map_err(DaemonError::from)?,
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
                    browser.eval = Some(EvalApproval::new(digest, self.browsers.now(), None));
                    Ok(BrowserReply::Ack)
                }
                _ => unreachable!("Host browser request selected above"),
            }
        };
        let result = tokio::select! {
            result = timeout(ACTION_LIMIT, run) => match result {
                Ok(result) => result,
                Err(_) => {
                    self.browsers.remove_host(&row);
                    return Err(BrowserError::Driver("Host browser operation timed out".into()).into());
                }
            },
            _ = cancelled.changed() => return Err(unknown()),
        };
        if !browser.engine.live() {
            self.browsers.remove_host(&row);
        }
        result
    }

    pub(crate) async fn open_host_browser(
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
            let state = self.state.clone();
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
        let permit = self.browsers.host_permit()?;
        let engine = if executor == local {
            let url = target_url(executor, &target)?;
            timeout(OPEN_LIMIT, Chrome::open(&url, viewport))
                .await
                .map_err(|_| unavailable())?
                .map(|chrome| Engine::Local(Box::new(chrome)))
                .map_err(DaemonError::from)?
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
        let now_ms = self.browsers.now();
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
        self.browsers.insert_host(row)?;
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
                        .map_err(DaemonError::from)?,
                );
                let capture = if opts.screenshot {
                    let png = chrome.screenshot().await.map_err(DaemonError::from)?;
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
            _ => return Err(BrowserError::CaptureUnavailable.into()),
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
        let mode = match browser.engine {
            Engine::Local(_) => HostBrowserMode::Local,
            Engine::Peer(_) => HostBrowserMode::ScopedPeer,
            Engine::Closed => return Err(unknown()),
        };
        mode.authorize(&op)?;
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
                        .map_err(DaemonError::from)?
                }
                op => chrome
                    .act(engine_action(scope.executor, op)?)
                    .await
                    .map_err(DaemonError::from)?,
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
        let state = self.state.clone();
        state.kernel.authorize(principal, operation, self.now())?;
        if !live_scope(&state, scope) {
            return Err(unknown());
        }
        Ok(())
    }

    pub(crate) async fn host_browser_info(
        &self,
        principal: &CallerPrincipal,
        row: Rc<Row>,
    ) -> Option<BrowserInfo> {
        let scope = row.scope;
        let handle = scope.handle;
        self.authorize_host_browser(
            principal,
            scope,
            Operation::BrowserRead(handle.session, scope.owner),
        )
        .await
        .ok()?;
        let browser = row.private.try_lock().ok()?;
        Some(BrowserInfo {
            handle,
            location: BrowserLocation::Host(scope.executor),
            target: browser_projection::safe_target(&browser.target),
            profile: BrowserProfile::Ephemeral,
            created_by: scope.owner,
            controlled_by: browser.controller,
            state: browser.state.clone(),
        })
    }

    pub(crate) async fn reap_host_browsers(&self) {
        let rows = self.browsers.host_rows();
        if rows.is_empty() {
            return;
        }
        let expired = {
            let state = self.state.clone();
            let now = self.browsers.now();
            rows.iter()
                .filter(|row| {
                    row.expired(now)
                        || !live_scope(&state, row.scope)
                        || row
                            .private
                            .try_lock()
                            .is_ok_and(|browser| !browser.engine.live())
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        for row in expired {
            self.browsers.remove_host(&row);
        }
    }
}

fn live_scope(state: &ExecContext, scope: Scope) -> bool {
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
    target.validate().map_err(DaemonError::from)?;
    match target {
        BrowserTarget::Url(url) => normalize_http_url(url).map_err(DaemonError::from),
        BrowserTarget::HostPort { host, port, path } if *host == executor => {
            Ok(format!("http://127.0.0.1:{port}{path}"))
        }
        _ => Err(GateError::Unauthorized.into()),
    }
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

fn unavailable() -> crate::error::DaemonError {
    BrowserError::HostUnsupported.into()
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
