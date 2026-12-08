//! Browser handles are bound to an exact authenticated desktop connection.

use super::browser_projection as projection;

use std::{collections::BTreeMap, rc::Rc};

use octoii_core::{
    BlockKind, CallerPrincipal, GateError, Operation, ProcInstance, SessionId,
    browser::{
        BrowserError, BrowserHandle, BrowserInfo, BrowserLocation, BrowserOp, BrowserOwner,
        BrowserProfile, BrowserReply, BrowserRequest, BrowserTarget, BrowserViewport,
        ObserveOptions, PageState, PageView, normalize_http_url,
    },
};
use tokio::sync::Mutex;
use {
    octoii_protocol::browser::{BrowserCitation, BrowserCommand, BrowserCommandReply, BrowserPane},
    octoii_protocol::window::{
        AnchoredDraft, BlockPlacement, PaneRef, WindowCommand, WindowError, WindowReply,
    },
};

use crate::manager::browser_port::BrowserPort;
type Result<T> = std::result::Result<T, crate::error::DaemonError>;

use super::WindowService;

const MAX_BROWSERS: usize = 16;
const EVAL_APPROVAL_TTL_MS: u64 = 60_000;

pub(super) type BrowserRegistry = BTreeMap<BrowserHandle, Rc<Mutex<BrowserSession>>>;

pub(super) struct BrowserSession {
    window: [u8; 32],
    pane: PaneRef,
    mount: BrowserPane,
    target: BrowserTarget,
    state: PageState,
    port: Option<BrowserPort>,
    eval: Option<([u8; 32], u64, u64)>,
    ready: bool,
}

impl WindowService {
    pub(crate) async fn browser(
        &self,
        principal: &CallerPrincipal,
        request: BrowserRequest,
    ) -> Result<BrowserReply> {
        request.validate().map_err(GateError::Browser)?;
        match request {
            BrowserRequest::Open {
                session,
                location,
                target,
                profile,
                viewport,
            } => {
                if location != BrowserLocation::Client {
                    return Err(GateError::Browser(BrowserError::HostUnsupported).into());
                }
                let session = self.browser_session(principal, session).await?;
                return self
                    .open_browser(principal, session, target, profile, viewport)
                    .await;
            }
            BrowserRequest::List { session } => {
                return self.list_browsers(principal, session).await;
            }
            BrowserRequest::Handoff { block } => {
                let target = self.runtime.browser_handoff(principal, block).await?;
                return self
                    .open_browser(
                        principal,
                        block.session_id,
                        target,
                        BrowserProfile::Ephemeral,
                        None,
                    )
                    .await;
            }
            _ => {}
        }
        let handle = match &request {
            BrowserRequest::Observe { handle, .. }
            | BrowserRequest::Act { handle, .. }
            | BrowserRequest::Close { handle }
            | BrowserRequest::TakeControl { handle }
            | BrowserRequest::Release { handle }
            | BrowserRequest::SetProfile { handle, .. }
            | BrowserRequest::ApproveEval { handle, .. } => *handle,
            _ => unreachable!("creation and list already routed"),
        };
        let row = self.browser_row(handle)?;
        let mut row = row.lock().await;
        self.check_browser(&row)?;
        let own = row.mount.created_by;
        let session = handle.session;
        match request {
            BrowserRequest::Observe { opts, .. } => {
                let view = self.observe_browser(principal, &mut row, opts).await?;
                Ok(BrowserReply::Observed(view))
            }
            BrowserRequest::Act { op, .. } => {
                self.runtime
                    .browser_authorize(principal, Operation::BrowserAct(session, own))
                    .await?;
                let human = principal.is_human();
                if !human {
                    check_agent_control(principal, &row.mount)?;
                }
                if let BrowserOp::Eval { expr } = op {
                    self.runtime
                        .browser_authorize(principal, Operation::BrowserEval(session))
                        .await?;
                    let digest = handle.eval_digest(&expr);
                    if row.mount.profile != BrowserProfile::Ephemeral {
                        return Err(GateError::Browser(BrowserError::HumanControlled).into());
                    }
                    if !row.eval.is_some_and(|(approved, until, revision)| {
                        approved == digest
                            && until > self.runtime.now()
                            && revision == row.mount.revision
                    }) {
                        return Err(GateError::Browser(BrowserError::EvalApprovalRequired {
                            digest,
                        })
                        .into());
                    }
                    row.eval = None;
                    let view = self
                        .observe_browser(principal, &mut row, ObserveOptions::default())
                        .await?;
                    return projection::evaluate(view, &expr).map(BrowserReply::Acted);
                }
                if human && row.mount.controller != BrowserOwner::Human {
                    let mut mount = row.mount.clone();
                    mount.controller = BrowserOwner::Human;
                    self.update_browser(&mut row, mount).await?;
                }
                self.act_browser(principal, &mut row, op)
                    .await
                    .map(BrowserReply::Acted)
            }
            BrowserRequest::Close { .. } => {
                if principal.is_human() {
                    self.runtime
                        .browser_authorize(principal, Operation::BrowserManage(session))
                        .await?;
                } else {
                    self.runtime
                        .browser_authorize(principal, Operation::BrowserAct(session, own))
                        .await?;
                    check_agent_control(principal, &row.mount)?;
                }
                let close = self
                    .browser_native(
                        &row.pane,
                        BrowserCommand::Close {
                            revision: row.mount.revision,
                            human: principal.is_human(),
                        },
                    )
                    .await?;
                if close != BrowserCommandReply::Ack {
                    return Err(GateError::Browser(BrowserError::ClientUnavailable).into());
                }
                self.browsers.borrow_mut().remove(&handle);
                row.ready = false;
                row.port = None;
                Ok(BrowserReply::Ack)
            }
            BrowserRequest::ApproveEval { digest, .. } => {
                self.runtime
                    .browser_authorize(principal, Operation::BrowserEval(session))
                    .await?;
                if row.mount.profile != BrowserProfile::Ephemeral {
                    return Err(GateError::Browser(BrowserError::HumanControlled).into());
                }
                row.eval = Some((
                    digest,
                    self.runtime.now().saturating_add(EVAL_APPROVAL_TTL_MS),
                    row.mount.revision,
                ));
                Ok(BrowserReply::Ack)
            }
            request => {
                self.runtime
                    .browser_authorize(principal, Operation::BrowserManage(session))
                    .await?;
                let mut mount = row.mount.clone();
                match request {
                    BrowserRequest::TakeControl { .. } => mount.controller = BrowserOwner::Human,
                    BrowserRequest::Release { .. }
                        if mount.profile == BrowserProfile::Ephemeral =>
                    {
                        mount.controller = mount.created_by;
                    }
                    BrowserRequest::Release { .. } => {
                        return Err(GateError::Browser(BrowserError::HumanControlled).into());
                    }
                    BrowserRequest::SetProfile { profile, .. } => {
                        // A tunnel credential belongs to one ephemeral Browser, never a shared store.
                        if row.port.is_some() && profile != BrowserProfile::Ephemeral {
                            return Err(GateError::Browser(BrowserError::InvalidRequest(
                                "HostPort pages require separate ephemeral storage".into(),
                            ))
                            .into());
                        }
                        mount.profile = profile;
                        mount.controller = BrowserOwner::Human;
                    }
                    _ => unreachable!("browser request was already routed"),
                }
                self.update_browser(&mut row, mount).await?;
                Ok(BrowserReply::Ack)
            }
        }
    }

    async fn browser_session(
        &self,
        principal: &CallerPrincipal,
        requested: Option<SessionId>,
    ) -> Result<SessionId> {
        if let Some(claims) = principal.proc_claims() {
            return if requested.is_none_or(|session| session == claims.session) {
                Ok(claims.session)
            } else {
                Err(GateError::Unauthorized.into())
            };
        }
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        if let Some(session) = requested {
            return Ok(session);
        }
        if let Some(session) = self.status().await?.pane.map(|pane| pane.block.session_id) {
            return Ok(session);
        }
        self.runtime
            .browser_default_session()
            .await
            .ok_or_else(|| GateError::UnknownSession.into())
    }

    async fn open_browser(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        target: BrowserTarget,
        profile: BrowserProfile,
        viewport: Option<BrowserViewport>,
    ) -> Result<BrowserReply> {
        if viewport.is_some_and(|viewport| viewport.color_scheme.is_some()) {
            return Err(GateError::Browser(BrowserError::Unimplemented(
                "native color-scheme override".into(),
            ))
            .into());
        }
        self.runtime
            .browser_authorize(principal, Operation::BrowserOpen(session))
            .await?;
        let owner = if let Some(claims) = principal.proc_claims() {
            if profile != BrowserProfile::Ephemeral {
                return Err(GateError::Browser(BrowserError::HumanControlled).into());
            }
            BrowserOwner::Proc(claims.instance)
        } else if principal.is_human() {
            BrowserOwner::Human
        } else {
            return Err(GateError::Unauthorized.into());
        };
        let window = self
            .display
            .borrow()
            .as_ref()
            .map(|peer| peer.draft_token)
            .ok_or(GateError::Browser(BrowserError::ClientUnavailable))?;
        let handle = BrowserHandle {
            session,
            id: rand::random(),
        };
        let (native_url, port) = self
            .resolve_browser_target(principal, session, &target, &profile)
            .await?;
        let mount = BrowserPane {
            handle,
            native_url,
            target: projection::safe_target(&target),
            profile,
            viewport,
            created_by: owner,
            controller: owner,
            revision: 1,
            capture: false,
        };
        let block = self.runtime.browser_block(mount.clone()).await?;
        self.runtime
            .browser_authorize(principal, Operation::BrowserOpen(session))
            .await?;
        if !self.validate_display(&window) {
            return Err(GateError::Browser(BrowserError::ClientUnavailable).into());
        }
        let row = Rc::new(Mutex::new(BrowserSession {
            window,
            pane: block.pane.clone(),
            mount,
            state: projection::initial_state(&target),
            target,
            port,
            eval: None,
            ready: false,
        }));
        {
            let mut rows = self.browsers.borrow_mut();
            if rows.len() >= MAX_BROWSERS || rows.contains_key(&handle) {
                return Err(GateError::Browser(BrowserError::InvalidRequest(
                    "browser pane limit reached".into(),
                ))
                .into());
            }
            rows.insert(handle, row.clone());
        }
        let open = WindowCommand::Open {
            block,
            place: BlockPlacement::Right,
            focus: principal.is_human(),
            scope: (!principal.is_human()).then_some(session),
        };
        match self.request(open).await {
            Ok(WindowReply::Ack) if self.validate_display(&window) => {
                row.lock().await.ready = true;
                Ok(BrowserReply::Opened(handle))
            }
            _ => {
                self.browsers.borrow_mut().remove(&handle);
                Err(GateError::Browser(BrowserError::ClientUnavailable).into())
            }
        }
    }

    async fn resolve_browser_target(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        target: &BrowserTarget,
        profile: &BrowserProfile,
    ) -> Result<(String, Option<BrowserPort>)> {
        match target {
            BrowserTarget::Url(url) => {
                Ok((normalize_http_url(url).map_err(GateError::Browser)?, None))
            }
            BrowserTarget::HostPort { host, port, path } => {
                if *profile != BrowserProfile::Ephemeral {
                    return Err(GateError::Browser(BrowserError::InvalidRequest(
                        "HostPort pages require separate ephemeral storage".into(),
                    ))
                    .into());
                }
                let window = self
                    .display
                    .borrow()
                    .as_ref()
                    .map(|peer| peer.active.subscribe())
                    .ok_or(GateError::Browser(BrowserError::ClientUnavailable))?;
                let mut port = self
                    .runtime
                    .open_browser_port(principal, session, *host, *port)
                    .await?;
                port.bind_window(window)?;
                let url = format!("{}{}", port.base_url(), path.trim_start_matches('/'));
                Ok((url, Some(port)))
            }
        }
    }

    async fn act_browser(
        &self,
        principal: &CallerPrincipal,
        row: &mut BrowserSession,
        op: BrowserOp,
    ) -> Result<PageState> {
        if let BrowserOp::Navigate { target } = op {
            let (native_url, port) = self
                .resolve_browser_target(
                    principal,
                    row.mount.handle.session,
                    &target,
                    &row.mount.profile,
                )
                .await?;
            self.check_browser(row)?;
            self.runtime
                .browser_authorize(
                    principal,
                    Operation::BrowserAct(row.mount.handle.session, row.mount.created_by),
                )
                .await?;
            let mut mount = row.mount.clone();
            mount.native_url = native_url;
            mount.target = projection::safe_target(&target);
            self.update_browser(row, mount).await?;
            row.target = target;
            row.port = port;
            row.state = projection::initial_state(&row.target);
            return Ok(row.state.clone());
        }
        if let BrowserOp::Resize { viewport } = op {
            if viewport.color_scheme.is_some() {
                return Err(GateError::Browser(BrowserError::Unimplemented(
                    "native color-scheme override".into(),
                ))
                .into());
            }
            let mut mount = row.mount.clone();
            mount.viewport = Some(viewport);
            self.update_browser(row, mount).await?;
            return Ok(row.state.clone());
        }
        let command = match op {
            BrowserOp::Upload { target, paths } => {
                if !principal.is_human() || row.port.is_some() {
                    return Err(GateError::Unauthorized.into());
                }
                let files = self
                    .runtime
                    .browser_upload(principal, row.mount.handle.session, &paths)
                    .await?;
                BrowserCommand::Upload {
                    revision: row.mount.revision,
                    human: true,
                    reference: target,
                    files,
                }
            }
            op => BrowserCommand::Act {
                op,
                revision: row.mount.revision,
                human: principal.is_human(),
            },
        };
        self.check_browser(row)?;
        let BrowserCommandReply::State(state) = self.browser_native(&row.pane, command).await?
        else {
            return Err(GateError::Browser(BrowserError::ClientUnavailable).into());
        };
        row.state = projection::safe_state(state, &row.target);
        Ok(row.state.clone())
    }

    async fn observe_browser(
        &self,
        principal: &CallerPrincipal,
        row: &mut BrowserSession,
        opts: ObserveOptions,
    ) -> Result<Box<PageView>> {
        let session = row.mount.handle.session;
        let owner = row.mount.created_by;
        self.runtime
            .browser_authorize(principal, Operation::BrowserRead(session, owner))
            .await?;
        if opts.screenshot {
            for operation in [
                Operation::BrowserCapture(session, owner),
                Operation::UiShot(session),
            ] {
                self.runtime.browser_authorize(principal, operation).await?;
            }
            if !row.mount.capture {
                return Err(GateError::Browser(BrowserError::CaptureUnavailable).into());
            }
        }
        self.check_browser(row)?;
        let BrowserCommandReply::View(mut view) = self
            .browser_native(&row.pane, BrowserCommand::Inspect { after: opts.after })
            .await?
        else {
            return Err(GateError::Browser(BrowserError::ClientUnavailable).into());
        };
        projection::sanitize_view(&mut view, &row.target);
        self.runtime
            .browser_authorize(principal, Operation::BrowserRead(session, owner))
            .await?;
        row.state = view.state.clone();
        Ok(view)
    }

    async fn update_browser(&self, row: &mut BrowserSession, mut next: BrowserPane) -> Result<()> {
        self.check_browser(row)?;
        next.revision = row
            .mount
            .revision
            .checked_add(1)
            .ok_or(GateError::Browser(BrowserError::ClientUnavailable))?;
        if self
            .browser_native(&row.pane, BrowserCommand::Update(next.clone()))
            .await?
            != BrowserCommandReply::Ack
        {
            return Err(GateError::Browser(BrowserError::ClientUnavailable).into());
        }
        row.eval = None;
        row.mount = next;
        Ok(())
    }

    async fn list_browsers(
        &self,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
    ) -> Result<BrowserReply> {
        if let Some(session) = session {
            self.runtime
                .browser_authorize(principal, Operation::BrowserList(session))
                .await?;
        }
        let rows: Vec<_> = self.browsers.borrow().values().cloned().collect();
        let mut entries = Vec::new();
        for row in rows {
            let row = row.lock().await;
            let handle = row.mount.handle;
            if session.is_some_and(|session| session != handle.session)
                || self.check_browser(&row).is_err()
            {
                continue;
            }
            let op = Operation::BrowserRead(handle.session, row.mount.created_by);
            if self.runtime.browser_authorize(principal, op).await.is_ok() {
                entries.push(BrowserInfo {
                    handle,
                    location: BrowserLocation::Client,
                    target: projection::safe_target(&row.target),
                    profile: row.mount.profile.clone(),
                    created_by: row.mount.created_by,
                    controlled_by: row.mount.controller,
                    state: row.state.clone(),
                });
            }
        }
        Ok(BrowserReply::Listed(entries))
    }

    fn browser_row(&self, handle: BrowserHandle) -> Result<Rc<Mutex<BrowserSession>>> {
        self.browsers
            .borrow()
            .get(&handle)
            .cloned()
            .ok_or_else(|| GateError::Browser(BrowserError::UnknownHandle).into())
    }

    fn check_browser(&self, row: &BrowserSession) -> Result<()> {
        if row.ready && self.validate_display(&row.window) {
            Ok(())
        } else {
            Err(GateError::Browser(BrowserError::ClientUnavailable).into())
        }
    }

    async fn browser_native(
        &self,
        pane: &PaneRef,
        command: BrowserCommand,
    ) -> Result<BrowserCommandReply> {
        match self
            .request(WindowCommand::Browser {
                pane: pane.clone(),
                command: Box::new(command),
            })
            .await
        {
            Ok(WindowReply::Browser(result)) => {
                result.map_err(|error| GateError::Browser(error).into())
            }
            _ => Err(GateError::Browser(BrowserError::ClientUnavailable).into()),
        }
    }

    pub(super) async fn authorize_browser_pane(
        &self,
        principal: &CallerPrincipal,
        handle: BrowserHandle,
        pane: &PaneRef,
    ) -> Result<()> {
        let row = self.browser_row(handle)?;
        let row = row.lock().await;
        self.check_browser(&row)?;
        if &row.pane != pane {
            return Err(WindowError::PaneChanged.into());
        }
        self.runtime
            .browser_authorize(
                principal,
                Operation::BrowserRead(handle.session, row.mount.created_by),
            )
            .await
    }

    pub(super) async fn browser_cite(
        &self,
        pane: PaneRef,
        target: ProcInstance,
        cite: BrowserCitation,
    ) -> Result<AnchoredDraft> {
        let BlockKind::Browser(handle) = pane.kind else {
            return Err(WindowError::PaneChanged.into());
        };
        let human = CallerPrincipal::human_root();
        self.authorize_browser_pane(&human, handle, &pane).await?;
        let draft = projection::cite_text(cite)?;
        self.runtime
            .record_browser_citation(handle.session, target, draft)
            .await
    }
}

fn check_agent_control(principal: &CallerPrincipal, mount: &BrowserPane) -> Result<()> {
    let caller = principal
        .proc_claims()
        .map(|claims| BrowserOwner::Proc(claims.instance));
    if caller != Some(mount.created_by) {
        return Err(GateError::Unauthorized.into());
    }
    if mount.controller != mount.created_by || mount.profile != BrowserProfile::Ephemeral {
        return Err(GateError::Browser(BrowserError::HumanControlled).into());
    }
    Ok(())
}
