//! Browsers executed by the attached, authenticated Client display.

use std::rc::Rc;

use octoii_core::{
    BlockKind, CallerPrincipal, GateError, Operation, ProcInstance, SessionId,
    browser::{
        BrowserError, BrowserHandle, BrowserInfo, BrowserLocation, BrowserOp, BrowserOwner,
        BrowserProfile, BrowserReply, BrowserRequest, BrowserTarget, BrowserViewport,
        ObserveOptions, PageState, PageView, normalize_http_url,
    },
};
use octoii_protocol::{
    browser::{BrowserCitation, BrowserCommand, BrowserCommandReply, BrowserPane},
    window::{AnchoredDraft, PaneRef, WindowError},
};
use tokio::sync::Mutex;

use crate::exec::{ProcManager, browser_port::BrowserPort};

use super::{
    BrowserDisplay, BrowserService, DisplayBinding, EvalApproval, Result, browser_unavailable,
    projection,
};

pub(super) struct Row {
    pub(super) display: DisplayBinding,
    session: Mutex<BrowserSession>,
}

struct BrowserSession {
    pane: PaneRef,
    mount: BrowserPane,
    target: BrowserTarget,
    state: PageState,
    port: Option<BrowserPort>,
    eval: Option<EvalApproval>,
    ready: bool,
}

struct Registration<'a> {
    service: &'a BrowserService,
    handle: BrowserHandle,
    entry: Option<&'a Rc<Row>>,
}

impl Registration<'_> {
    fn commit(mut self) {
        self.entry = None;
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        if let Some(entry) = self.entry {
            self.service.remove_client(self.handle, entry);
        }
    }
}

pub(super) struct Client<'a, D> {
    pub(super) service: &'a BrowserService,
    pub(super) runtime: &'a ProcManager,
    pub(super) display: &'a D,
}

impl<D: BrowserDisplay> Client<'_, D> {
    pub(super) async fn request(
        &self,
        principal: &CallerPrincipal,
        entry: Rc<Row>,
        request: BrowserRequest,
    ) -> Result<BrowserReply> {
        let display = &entry.display;
        let mut row = entry.session.lock().await;
        let handle = row.mount.handle;
        self.check_browser(display, &row)?;
        let own = row.mount.created_by;
        let session = handle.session;
        match request {
            BrowserRequest::Observe { opts, .. } => {
                let view = self
                    .observe_browser(display, principal, &mut row, opts)
                    .await?;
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
                    if !row.eval.is_some_and(|approval| {
                        approval.valid(digest, self.service.now(), Some(row.mount.revision))
                    }) {
                        return Err(GateError::Browser(BrowserError::EvalApprovalRequired {
                            digest,
                        })
                        .into());
                    }
                    row.eval = None;
                    let view = self
                        .observe_browser(display, principal, &mut row, ObserveOptions::default())
                        .await?;
                    let state = self.service.evaluate(view, expr).await?;
                    for operation in [
                        Operation::BrowserAct(session, own),
                        Operation::BrowserEval(session),
                        Operation::BrowserRead(session, own),
                    ] {
                        self.runtime.browser_authorize(principal, operation).await?;
                    }
                    self.check_browser(display, &row)?;
                    return Ok(BrowserReply::Acted(state));
                }
                if human && row.mount.controller != BrowserOwner::Human {
                    let mut mount = row.mount.clone();
                    mount.controller = BrowserOwner::Human;
                    self.update_browser(display, &mut row, mount).await?;
                }
                self.act_browser(display, principal, &mut row, op)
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
                    .display
                    .execute_browser_command(
                        display,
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
                self.service.remove_client(handle, &entry);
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
                row.eval = Some(EvalApproval::new(
                    digest,
                    self.service.now(),
                    Some(row.mount.revision),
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
                self.update_browser(display, &mut row, mount).await?;
                Ok(BrowserReply::Ack)
            }
        }
    }

    pub(super) async fn session(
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
        if let Some(session) = self.display.focused_session().await? {
            return Ok(session);
        }
        self.runtime
            .browser_default_session()
            .await
            .ok_or_else(|| GateError::UnknownSession.into())
    }

    pub(super) async fn open(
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
        let display = self.display.binding().ok_or_else(browser_unavailable)?;
        let handle = BrowserHandle {
            session,
            id: rand::random(),
        };
        let (native_url, port) = self
            .resolve_browser_target(&display, principal, session, &target, &profile)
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
        self.check_display(&display)?;
        let entry = Rc::new(Row {
            display: display.clone(),
            session: Mutex::new(BrowserSession {
                pane: block.pane.clone(),
                mount,
                state: projection::initial_state(&target),
                target,
                port,
                eval: None,
                ready: false,
            }),
        });
        self.service.insert_client(handle, entry.clone())?;
        let pending = Registration {
            service: self.service,
            handle,
            entry: Some(&entry),
        };
        self.display
            .open_browser_pane(
                &display,
                block,
                principal.is_human(),
                (!principal.is_human()).then_some(session),
            )
            .await?;
        self.check_display(&display)?;
        entry.session.lock().await.ready = true;
        pending.commit();
        Ok(BrowserReply::Opened(handle))
    }

    async fn resolve_browser_target(
        &self,
        display: &DisplayBinding,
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
                self.check_display(display)?;
                let mut port = self
                    .runtime
                    .open_browser_port(principal, session, *host, *port)
                    .await?;
                port.bind_window(display.lifetime.clone())?;
                let url = format!("{}{}", port.base_url(), path.trim_start_matches('/'));
                Ok((url, Some(port)))
            }
        }
    }

    async fn act_browser(
        &self,
        display: &DisplayBinding,
        principal: &CallerPrincipal,
        row: &mut BrowserSession,
        op: BrowserOp,
    ) -> Result<PageState> {
        if let BrowserOp::Navigate { target } = op {
            let (native_url, port) = self
                .resolve_browser_target(
                    display,
                    principal,
                    row.mount.handle.session,
                    &target,
                    &row.mount.profile,
                )
                .await?;
            self.check_browser(display, row)?;
            self.runtime
                .browser_authorize(
                    principal,
                    Operation::BrowserAct(row.mount.handle.session, row.mount.created_by),
                )
                .await?;
            let mut mount = row.mount.clone();
            mount.native_url = native_url;
            mount.target = projection::safe_target(&target);
            self.update_browser(display, row, mount).await?;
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
            self.update_browser(display, row, mount).await?;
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
        self.check_browser(display, row)?;
        let BrowserCommandReply::State(state) = self
            .display
            .execute_browser_command(display, &row.pane, command)
            .await?
        else {
            return Err(GateError::Browser(BrowserError::ClientUnavailable).into());
        };
        row.state = projection::safe_state(state, &row.target);
        Ok(row.state.clone())
    }

    async fn observe_browser(
        &self,
        display: &DisplayBinding,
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
        self.check_browser(display, row)?;
        let BrowserCommandReply::View(mut view) = self
            .display
            .execute_browser_command(
                display,
                &row.pane,
                BrowserCommand::Inspect { after: opts.after },
            )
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

    async fn update_browser(
        &self,
        display: &DisplayBinding,
        row: &mut BrowserSession,
        mut next: BrowserPane,
    ) -> Result<()> {
        self.check_browser(display, row)?;
        next.revision = row
            .mount
            .revision
            .checked_add(1)
            .ok_or(GateError::Browser(BrowserError::ClientUnavailable))?;
        if self
            .display
            .execute_browser_command(display, &row.pane, BrowserCommand::Update(next.clone()))
            .await?
            != BrowserCommandReply::Ack
        {
            return Err(GateError::Browser(BrowserError::ClientUnavailable).into());
        }
        row.eval = None;
        row.mount = next;
        Ok(())
    }

    fn check_display(&self, display: &DisplayBinding) -> Result<()> {
        if display.lifetime.has_changed().is_ok()
            && self
                .display
                .binding()
                .is_some_and(|current| current.id == display.id)
        {
            Ok(())
        } else {
            Err(browser_unavailable())
        }
    }

    fn check_browser(&self, display: &DisplayBinding, row: &BrowserSession) -> Result<()> {
        if row.ready {
            self.check_display(display)
        } else {
            Err(browser_unavailable())
        }
    }

    pub(super) async fn info(
        &self,
        principal: &CallerPrincipal,
        entry: Rc<Row>,
    ) -> Option<BrowserInfo> {
        let row = entry.session.lock().await;
        self.check_browser(&entry.display, &row).ok()?;
        let handle = row.mount.handle;
        self.runtime
            .browser_authorize(
                principal,
                Operation::BrowserRead(handle.session, row.mount.created_by),
            )
            .await
            .ok()?;
        Some(BrowserInfo {
            handle,
            location: BrowserLocation::Client,
            target: projection::safe_target(&row.target),
            profile: row.mount.profile.clone(),
            created_by: row.mount.created_by,
            controlled_by: row.mount.controller,
            state: row.state.clone(),
        })
    }

    pub(super) async fn authorize_pane(
        &self,
        principal: &CallerPrincipal,
        handle: BrowserHandle,
        pane: &PaneRef,
    ) -> Result<()> {
        let super::Backend::Client(entry) = self.service.row(handle)? else {
            return Err(super::unknown_browser());
        };
        let row = entry.session.lock().await;
        self.check_browser(&entry.display, &row)?;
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

    pub(super) async fn cite(
        &self,
        pane: PaneRef,
        target: ProcInstance,
        cite: BrowserCitation,
    ) -> Result<AnchoredDraft> {
        let BlockKind::Browser(handle) = pane.kind else {
            return Err(WindowError::PaneChanged.into());
        };
        let human = CallerPrincipal::human_root();
        self.authorize_pane(&human, handle, &pane).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::BlockRef;
    use octoii_protocol::storage::{VolumeCursor, VolumeId};
    use octoii_runtime::HostClock;
    use tokio::sync::watch;

    #[test]
    fn disconnect_and_cancel_remove_only_the_exact_display_registration() {
        let service = BrowserService::new(
            HostClock::new(),
            Default::default(),
            crate::automation::worker_pool::WorkerPool::start().unwrap(),
        );
        let handle = BrowserHandle {
            session: SessionId([1; 16]),
            id: [2; 16],
        };
        let row = |display: DisplayBinding| {
            let kind = BlockKind::Browser(handle);
            let target = BrowserTarget::Url("https://example.test/".into());
            Rc::new(Row {
                display,
                session: Mutex::new(BrowserSession {
                    pane: PaneRef {
                        block: BlockRef::for_kind(handle.session, &kind),
                        kind,
                        owner: ProcInstance {
                            proc_id: octoii_core::ProcId(handle.id),
                            instance_gen: 0,
                        },
                        source_cursor: VolumeCursor::new(VolumeId([3; 16]), 1, 0, 1, [4; 32]),
                        recorded: None,
                    },
                    mount: BrowserPane {
                        handle,
                        native_url: "https://example.test/".into(),
                        target: target.clone(),
                        profile: BrowserProfile::Ephemeral,
                        viewport: None,
                        created_by: BrowserOwner::Human,
                        controller: BrowserOwner::Human,
                        revision: 1,
                        capture: false,
                    },
                    state: projection::initial_state(&target),
                    target,
                    port: None,
                    eval: None,
                    ready: false,
                }),
            })
        };
        let (_old_display, old_lifetime) = watch::channel(());
        let (_new_display, new_lifetime) = watch::channel(());
        let old = row(DisplayBinding {
            id: [5; 32],
            lifetime: old_lifetime,
        });
        let new = row(DisplayBinding {
            id: [6; 32],
            lifetime: new_lifetime,
        });
        service.insert_client(handle, old.clone()).unwrap();
        let pending = Registration {
            service: &service,
            handle,
            entry: Some(&old),
        };
        assert!(service.insert_client(handle, new.clone()).is_err());

        service.disconnect_display(old.display.id);
        assert!(service.row(handle).is_err());
        service.insert_client(handle, new.clone()).unwrap();
        drop(pending);
        service.disconnect_display(old.display.id);
        assert!(
            matches!(service.row(handle), Ok(super::super::Backend::Client(current)) if Rc::ptr_eq(&current, &new))
        );
        service.disconnect_display(new.display.id);
        assert!(service.row(handle).is_err());
    }
}
