//! Browser identity, lifetime, and authorized backend dispatch.

mod client;
pub(crate) mod projection;

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::{Arc, Mutex},
};

use octoii_core::{
    CallerPrincipal, GateError, HostId, Operation, ProcInstance, SessionId,
    browser::{
        BrowserError, BrowserHandle, BrowserLocation, BrowserOp, BrowserProfile, BrowserReply,
        BrowserRequest, PageState, PageView,
    },
};
use octoii_protocol::{
    browser::{BrowserCitation, BrowserCommand, BrowserCommandReply},
    window::{AnchoredDraft, MountedBlock, PaneRef},
};
use octoii_runtime::HostClock;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::{
    automation::worker_pool::WorkerPool,
    error::DaemonError,
    exec::{ProcManager, browser_port::PortLeasePool, host_browser::Row as HostRow},
};

pub(crate) type Result<T> = std::result::Result<T, DaemonError>;

const MAX_HOST_HANDLES: usize = 8;
const MAX_CLIENT_HANDLES: usize = 16;
const EVAL_APPROVAL_TTL_MS: u64 = 60_000;

/// The authenticated display connection. Its lifetime also revokes the
/// browser's loopback port lease when that display disconnects.
#[derive(Clone)]
pub(crate) struct DisplayBinding {
    pub(crate) id: [u8; 32],
    pub(crate) lifetime: watch::Receiver<()>,
}

/// Typed operations on one authenticated display without depending on RPC.
pub(crate) trait BrowserDisplay {
    fn binding(&self) -> Option<DisplayBinding>;

    async fn focused_session(&self) -> Result<Option<SessionId>>;

    async fn open_browser_pane(
        &self,
        display: &DisplayBinding,
        block: MountedBlock,
        focus: bool,
        scope: Option<SessionId>,
    ) -> Result<()>;

    async fn execute_browser_command(
        &self,
        display: &DisplayBinding,
        pane: &PaneRef,
        command: BrowserCommand,
    ) -> Result<BrowserCommandReply>;
}

#[derive(Clone)]
enum Backend {
    Client(Rc<client::Row>),
    Host(Rc<HostRow>),
}

#[derive(Default)]
struct Registry {
    rows: BTreeMap<BrowserHandle, Backend>,
    inbound: BTreeSet<(HostId, BrowserHandle)>,
    clients: usize,
}

pub(crate) struct BrowserService {
    registry: Mutex<Registry>,
    clock: HostClock,
    host_permits: Arc<Semaphore>,
    pub(crate) ports: PortLeasePool,
    workers: WorkerPool,
}

impl BrowserService {
    pub(crate) fn new(clock: HostClock, ports: PortLeasePool, workers: WorkerPool) -> Self {
        Self {
            registry: Mutex::default(),
            clock,
            host_permits: Arc::new(Semaphore::new(MAX_HOST_HANDLES)),
            ports,
            workers,
        }
    }

    pub(crate) async fn evaluate(
        &self,
        view: Box<PageView>,
        expression: String,
    ) -> Result<PageState> {
        self.workers
            .run(move || projection::evaluate(view, &expression))
            .await
            .map_err(|_| BrowserError::Driver("approved expression worker unavailable".into()))?
    }

    pub(crate) fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(crate) fn clock(&self) -> &HostClock {
        &self.clock
    }

    /// Clone the selected backend under L3. The operation may then acquire its
    /// own backend lock without holding the synchronous registry guard.
    fn row(&self, handle: BrowserHandle) -> Result<Backend> {
        self.registry
            .lock()
            .expect("browser registry lock")
            .rows
            .get(&handle)
            .cloned()
            .ok_or_else(unknown_browser)
    }

    pub(crate) fn host_rows(&self) -> Vec<Rc<HostRow>> {
        self.registry
            .lock()
            .expect("browser registry lock")
            .rows
            .values()
            .filter_map(|row| match row {
                Backend::Host(row) => Some(row.clone()),
                Backend::Client(_) => None,
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn has_host(&self, handle: BrowserHandle) -> bool {
        matches!(self.row(handle), Ok(Backend::Host(_)))
    }

    #[cfg(test)]
    pub(crate) fn inbound_is_empty(&self) -> bool {
        self.registry
            .lock()
            .expect("browser registry lock")
            .inbound
            .is_empty()
    }

    pub(crate) fn host_permit(&self) -> Result<OwnedSemaphorePermit> {
        self.host_permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| BrowserError::InvalidRequest("Host browser limit reached".into()).into())
    }

    pub(crate) fn insert_host(&self, row: Rc<HostRow>) -> Result<()> {
        let mut registry = self.registry.lock().expect("browser registry lock");
        let std::collections::btree_map::Entry::Vacant(entry) = registry.rows.entry(row.handle())
        else {
            return Err(GateError::AlreadyExists.into());
        };
        entry.insert(Backend::Host(row));
        Ok(())
    }

    pub(crate) fn remove_host(&self, row: &Rc<HostRow>) {
        let removed = {
            let mut registry = self.registry.lock().expect("browser registry lock");
            let handle = row.handle();
            if matches!(registry.rows.get(&handle), Some(Backend::Host(current)) if Rc::ptr_eq(current, row))
            {
                registry.rows.remove(&handle)
            } else {
                None
            }
        };
        if removed.is_some() {
            row.cancel();
        }
    }

    fn insert_client(&self, handle: BrowserHandle, row: Rc<client::Row>) -> Result<()> {
        let mut registry = self.registry.lock().expect("browser registry lock");
        if registry.clients >= MAX_CLIENT_HANDLES || registry.rows.contains_key(&handle) {
            return Err(BrowserError::InvalidRequest("browser pane limit reached".into()).into());
        }
        registry.rows.insert(handle, Backend::Client(row));
        registry.clients += 1;
        Ok(())
    }

    fn remove_client(&self, handle: BrowserHandle, row: &Rc<client::Row>) {
        let removed = {
            let mut registry = self.registry.lock().expect("browser registry lock");
            if matches!(registry.rows.get(&handle), Some(Backend::Client(current)) if Rc::ptr_eq(current, row))
            {
                registry.clients -= 1;
                registry.rows.remove(&handle)
            } else {
                None
            }
        };
        drop(removed);
    }

    pub(crate) fn disconnect_display(&self, display: [u8; 32]) {
        let removed = {
            let mut registry = self.registry.lock().expect("browser registry lock");
            let rows: Vec<_> = registry
                .rows
                .extract_if(
                    ..,
                    |_, row| matches!(row, Backend::Client(row) if row.display.id == display),
                )
                .collect();
            registry.clients -= rows.len();
            rows
        };
        drop(removed);
    }

    pub(crate) fn reserve_inbound(
        &self,
        peer: HostId,
        handle: BrowserHandle,
    ) -> Result<IncomingLease<'_>> {
        let permit = self.host_permit()?;
        let key = (peer, handle);
        if !self
            .registry
            .lock()
            .expect("browser registry lock")
            .inbound
            .insert(key)
        {
            return Err(GateError::Unauthorized.into());
        }
        Ok(IncomingLease {
            service: self,
            key,
            _permit: permit,
        })
    }

    pub(crate) async fn dispatch(
        &self,
        runtime: &ProcManager,
        display: Option<&impl BrowserDisplay>,
        principal: &CallerPrincipal,
        request: BrowserRequest,
    ) -> Result<BrowserReply> {
        request.validate().map_err(GateError::Browser)?;
        match request {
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
                        None => runtime
                            .browser_default_session()
                            .await
                            .ok_or(GateError::UnknownSession)?,
                    },
                };
                runtime
                    .open_host_browser(principal, session, executor, target, viewport)
                    .await
            }
            BrowserRequest::Open {
                location: BrowserLocation::Host(_),
                ..
            } => Err(BrowserError::HostUnsupported.into()),
            BrowserRequest::Open {
                session,
                target,
                profile,
                viewport,
                ..
            } => {
                let display = display.ok_or_else(browser_unavailable)?;
                let client = self.client(runtime, display);
                let session = client.session(principal, session).await?;
                client
                    .open(principal, session, target, profile, viewport)
                    .await
            }
            BrowserRequest::Handoff { block } => {
                let display = display.ok_or_else(browser_unavailable)?;
                let target = runtime.browser_handoff(principal, block).await?;
                self.client(runtime, display)
                    .open(
                        principal,
                        block.session_id,
                        target,
                        BrowserProfile::Ephemeral,
                        None,
                    )
                    .await
            }
            BrowserRequest::List { session } => {
                self.list(runtime, display, principal, session).await
            }
            BrowserRequest::Observe { handle, .. }
            | BrowserRequest::Act { handle, .. }
            | BrowserRequest::Close { handle }
            | BrowserRequest::TakeControl { handle }
            | BrowserRequest::Release { handle }
            | BrowserRequest::SetProfile { handle, .. }
            | BrowserRequest::ApproveEval { handle, .. } => match self.row(handle)? {
                Backend::Host(row) => runtime.host_browser_request(principal, row, request).await,
                Backend::Client(row) => {
                    let display = display.ok_or_else(unknown_browser)?;
                    self.client(runtime, display)
                        .request(principal, row, request)
                        .await
                }
            },
        }
    }

    fn client<'a, D: BrowserDisplay>(
        &'a self,
        runtime: &'a ProcManager,
        display: &'a D,
    ) -> client::Client<'a, D> {
        client::Client {
            service: self,
            runtime,
            display,
        }
    }

    pub(crate) async fn authorize_client_pane(
        &self,
        runtime: &ProcManager,
        display: &impl BrowserDisplay,
        principal: &CallerPrincipal,
        handle: BrowserHandle,
        pane: &PaneRef,
    ) -> Result<()> {
        self.client(runtime, display)
            .authorize_pane(principal, handle, pane)
            .await
    }

    pub(crate) async fn cite(
        &self,
        runtime: &ProcManager,
        display: &impl BrowserDisplay,
        pane: PaneRef,
        target: ProcInstance,
        citation: BrowserCitation,
    ) -> Result<AnchoredDraft> {
        self.client(runtime, display)
            .cite(pane, target, citation)
            .await
    }

    async fn list(
        &self,
        runtime: &ProcManager,
        display: Option<&impl BrowserDisplay>,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
    ) -> Result<BrowserReply> {
        if let Some(session) = session {
            runtime
                .browser_authorize(principal, Operation::BrowserList(session))
                .await?;
        }
        runtime.reap_host_browsers().await;
        let rows: Vec<_> = self
            .registry
            .lock()
            .expect("browser registry lock")
            .rows
            .iter()
            .filter(|(handle, _)| session.is_none_or(|id| id == handle.session))
            .map(|(_, row)| row.clone())
            .collect();
        let mut entries = Vec::new();
        for row in rows {
            let entry = match row {
                Backend::Host(row) => runtime.host_browser_info(principal, row).await,
                Backend::Client(row) => match display {
                    Some(display) => self.client(runtime, display).info(principal, row).await,
                    None => None,
                },
            };
            entries.extend(entry);
        }
        Ok(BrowserReply::Listed(entries))
    }
}

pub(crate) struct IncomingLease<'a> {
    service: &'a BrowserService,
    key: (HostId, BrowserHandle),
    _permit: OwnedSemaphorePermit,
}

impl Drop for IncomingLease<'_> {
    fn drop(&mut self) {
        self.service
            .registry
            .lock()
            .expect("browser registry lock")
            .inbound
            .remove(&self.key);
    }
}

/// A scoped peer browser can act only on its authorized loopback pages.
#[derive(Clone, Copy)]
pub(crate) enum HostBrowserMode {
    Local,
    ScopedPeer,
}

impl HostBrowserMode {
    pub(crate) fn authorize(self, op: &BrowserOp) -> std::result::Result<(), BrowserError> {
        if matches!(op, BrowserOp::Upload { .. }) {
            self.authorize_upload()?;
        }
        Ok(())
    }

    pub(crate) fn authorize_upload(self) -> std::result::Result<(), BrowserError> {
        match self {
            Self::Local => Ok(()),
            Self::ScopedPeer => Err(BrowserError::UnsupportedInScopedBrowser),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct EvalApproval {
    digest: [u8; 32],
    until_ms: u64,
    revision: Option<u64>,
}

impl EvalApproval {
    pub(crate) fn new(digest: [u8; 32], now_ms: u64, revision: Option<u64>) -> Self {
        Self {
            digest,
            until_ms: now_ms.saturating_add(EVAL_APPROVAL_TTL_MS),
            revision,
        }
    }

    pub(crate) fn valid(self, digest: [u8; 32], now_ms: u64, revision: Option<u64>) -> bool {
        self.digest == digest && self.until_ms > now_ms && self.revision == revision
    }
}

impl From<BrowserError> for DaemonError {
    fn from(error: BrowserError) -> Self {
        GateError::Browser(error).into()
    }
}

pub(crate) fn browser_unavailable() -> DaemonError {
    BrowserError::ClientUnavailable.into()
}

pub(crate) fn unknown_browser() -> DaemonError {
    BrowserError::UnknownHandle.into()
}
