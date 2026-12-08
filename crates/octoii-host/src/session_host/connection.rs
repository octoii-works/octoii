use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc, time::Duration};

use octoii_client::client::{OctoiiClient, WindowChannel};
use octoii_core::{
    AccessMode, BlockRef, DispatchId, ProcInstance, ProcRecord, SendReceipt, SessionId,
    SessionRecord, WorkMode,
};
use octoii_protocol::{
    attachments::ComposerAttachment,
    browser::{BrowserCitation, BrowserCommand, BrowserCommandReply},
    settings::{ModelInfo, ModelSelection},
    syscall::{Syscall, SyscallReply},
    window::{
        AnchoredDraft, BlockPlacement, BlockTarget, PaneRef, WindowAction, WindowCommand,
        WindowError, WindowReply, WindowRequest, WindowResponse, WindowResult,
    },
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, broadcast, mpsc, oneshot, watch},
    time::timeout,
};

use crate::{
    HostError, Result,
    browser::BrowserBridge,
    runtime::{AbortOnDrop, on_runtime},
};

use super::SessionState;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const ACTIVATION_EVENTS: usize = 16;

#[derive(Clone)]
pub struct WindowAccess {
    pub(crate) handle: Handle,
    pub(crate) client: OctoiiClient,
    pub(crate) lifetime: watch::Receiver<()>,
}

impl WindowAccess {
    pub fn is_connected(&self) -> bool {
        self.lifetime.has_changed().is_ok()
    }

    pub async fn closed(&self) {
        let _ = self.lifetime.clone().changed().await;
    }

    async fn call<T, F>(&self, work: impl FnOnce(OctoiiClient) -> F + Send + 'static) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let client = self.client.clone();
        self.while_connected(async move { work(client).await })
            .await
    }

    async fn while_connected<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let mut lifetime = self.lifetime.clone();
        on_runtime(&self.handle, async move {
            tokio::select! {
                biased;
                _ = lifetime.changed() => Err(HostError::Disconnected),
                result = work => result,
            }
        })
        .await
    }

    pub async fn open_block(
        &self,
        session: SessionId,
        target: BlockTarget,
        placement: BlockPlacement,
    ) -> Result<BlockRef> {
        self.call(
            move |client| async move { Ok(client.open_block(session, target, placement).await?) },
        )
        .await
    }

    async fn set_follow(&self, enabled: bool) -> Result<()> {
        self.call(move |client| async move {
            match client
                .window_action(WindowAction::FocusFollow { enabled })
                .await?
            {
                WindowResult::Ack => Ok(()),
                _ => Err(HostError::InvalidReply),
            }
        })
        .await
    }

    pub async fn send(
        &self,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> Result<SendReceipt> {
        self.call(move |client| async move {
            Ok(client
                .window_send_with_attachments(target, text, attachments)
                .await?)
        })
        .await
    }

    pub async fn send_draft(&self, draft: AnchoredDraft) -> Result<()> {
        self.call(move |client| async move { Ok(client.send_draft(draft).await?) })
            .await
    }

    pub async fn cite_browser(
        &self,
        pane: PaneRef,
        target: ProcInstance,
        citation: BrowserCitation,
    ) -> Result<AnchoredDraft> {
        self.call(
            move |client| async move { Ok(client.cite_browser(pane, target, citation).await?) },
        )
        .await
    }

    pub async fn cancel_turn(&self, target: ProcInstance, dispatch: DispatchId) -> Result<()> {
        self.call(
            move |client| async move { Ok(client.window_cancel_turn(target, dispatch).await?) },
        )
        .await
    }

    pub async fn configure(
        &self,
        target: ProcInstance,
        work: WorkMode,
        access: AccessMode,
    ) -> Result<()> {
        self.call(
            move |client| async move { Ok(client.window_configure(target, work, access).await?) },
        )
        .await
    }

    pub async fn model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelInfo>> {
        self.call(move |client| async move { Ok(client.window_model(target, selection).await?) })
            .await
    }
}

pub struct CapturedFrame {
    pub panes: Vec<PaneRef>,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

pub type CaptureFuture =
    Pin<Box<dyn Future<Output = std::result::Result<CapturedFrame, WindowError>> + Send + 'static>>;

pub trait CaptureSource: Send + Sync + 'static {
    fn capture(&self, panes: Vec<PaneRef>) -> CaptureFuture;
}

#[derive(Default)]
pub struct DisplayEffects {
    pub browser: Option<BrowserBridge>,
    pub capture: Option<Arc<dyn CaptureSource>>,
}

/// Dropping this owner closes the exact Window connection, including all
/// controls and subscriptions derived from its attested Window credential.
pub struct SessionHost {
    access: WindowAccess,
    operator: OctoiiClient,
    state: watch::Receiver<SessionState>,
    activation: broadcast::Sender<()>,
    local: mpsc::Sender<LocalRequest>,
    follow_write: Arc<Mutex<()>>,
    _task: AbortOnDrop,
}

impl SessionHost {
    pub async fn connect(
        handle: Handle,
        directory: PathBuf,
        operator: OctoiiClient,
        effects: DisplayEffects,
    ) -> Result<Self> {
        on_runtime(&handle.clone(), async move {
            let ticket = operator.issue_window_ticket().await?;
            let (channel, credential) = OctoiiClient::window(&directory, &ticket)
                .attach_window()
                .await?;
            let (life, lifetime) = watch::channel(());
            let access = WindowAccess {
                handle: handle.clone(),
                client: OctoiiClient::window(&directory, &credential),
                lifetime,
            };
            let (updates, state) = watch::channel(SessionState::default());
            let (activation, _) = broadcast::channel(ACTIVATION_EVENTS);
            let display_events = activation.clone();
            let (local, local_actions) = mpsc::channel(4);
            let task = handle.spawn(async move {
                let _life = life;
                let _ = serve(channel, updates, display_events, effects, local_actions).await;
            });
            Ok(Self {
                access,
                operator,
                state,
                activation,
                local,
                follow_write: Arc::new(Mutex::new(())),
                _task: AbortOnDrop(task.abort_handle()),
            })
        })
        .await
    }

    pub fn access(&self) -> WindowAccess {
        self.access.clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<SessionState> {
        self.state.clone()
    }

    pub fn subscribe_activation(&self) -> broadcast::Receiver<()> {
        self.activation.subscribe()
    }

    pub fn latest(&self) -> SessionState {
        self.state.borrow().clone()
    }

    pub async fn sessions(&self) -> Result<Vec<SessionRecord>> {
        let client = self.operator.clone();
        self.access
            .while_connected(async move {
                match client.call_syscall(Syscall::SessionList).await? {
                    SyscallReply::Sessions(sessions) => Ok(sessions),
                    _ => Err(HostError::InvalidReply),
                }
            })
            .await
    }

    pub async fn processes(&self, session: SessionId) -> Result<Vec<ProcRecord>> {
        let client = self.operator.clone();
        self.access
            .while_connected(async move {
                match client
                    .call_syscall(Syscall::List {
                        session: Some(session),
                    })
                    .await?
                {
                    SyscallReply::Processes(processes)
                        if processes.iter().all(|proc| proc.session_id == session) =>
                    {
                        Ok(processes)
                    }
                    _ => Err(HostError::InvalidReply),
                }
            })
            .await
    }

    pub async fn set_follow(&self, enabled: bool) -> Result<()> {
        let access = self.access.clone();
        let local = self.local.clone();
        let follow_write = self.follow_write.clone();
        // Finish both halves once admitted, even if the application's request
        // future is dropped. Both halves end with this display connection.
        self.access
            .handle
            .spawn(async move {
                let _serial = follow_write.lock().await;
                if !access.is_connected() {
                    return Err(HostError::Disconnected);
                }
                apply_local(&local, LocalAction::Follow(enabled)).await?;
                access.set_follow(enabled).await
            })
            .await?
    }

    pub async fn select_session(&self, session: SessionId) -> Result<()> {
        self.local(LocalAction::SelectSession(session)).await
    }

    pub async fn select_pane(&self, pane: PaneRef) -> Result<()> {
        self.local(LocalAction::SelectPane(Box::new(pane))).await
    }

    async fn local(&self, command: LocalAction) -> Result<()> {
        apply_local(&self.local, command).await
    }
}

enum LocalAction {
    Follow(bool),
    SelectSession(SessionId),
    SelectPane(Box<PaneRef>),
}

impl LocalAction {
    fn apply(self, state: &mut SessionState) -> std::result::Result<(), WindowError> {
        match self {
            Self::Follow(enabled) => state
                .apply(WindowCommand::FocusFollow {
                    enabled,
                    focus: false,
                    scope: None,
                })
                .map(drop),
            Self::SelectPane(pane) => state.apply(WindowCommand::Focus { pane: *pane }).map(drop),
            Self::SelectSession(session) => {
                state.select_session(session);
                Ok(())
            }
        }
    }
}

struct LocalRequest {
    command: LocalAction,
    applied: oneshot::Sender<std::result::Result<(), WindowError>>,
}

async fn apply_local(local: &mpsc::Sender<LocalRequest>, command: LocalAction) -> Result<()> {
    let (applied, done) = oneshot::channel();
    local
        .send(LocalRequest { command, applied })
        .await
        .map_err(|_| HostError::Disconnected)?;
    done.await
        .map_err(|_| HostError::Disconnected)?
        .map_err(HostError::from)
}

async fn serve(
    mut channel: WindowChannel,
    updates: watch::Sender<SessionState>,
    activation: broadcast::Sender<()>,
    mut effects: DisplayEffects,
    mut local: mpsc::Receiver<LocalRequest>,
) -> Result<()> {
    let mut state = SessionState::default();
    let mut last = 0_u64;
    loop {
        let WindowRequest { id, command } = {
            // Retain a partially read frame across local state changes.
            let request = channel.next_request();
            tokio::pin!(request);
            loop {
                tokio::select! {
                    request = &mut request => break request?,
                    action = local.recv() => {
                        let Some(action) = action else { return Ok(()); };
                        if action.applied.is_closed() { continue; }
                        let result = action.command.apply(&mut state);
                        if result.is_ok() {
                            retain_browsers(&state, &mut effects);
                            updates.send_replace(state.clone());
                        }
                        let _ = action.applied.send(result);
                    }
                }
            }
        };
        if last.checked_add(1) != Some(id) {
            return Err(HostError::InvalidReply);
        }
        last = id;
        let result = timeout(COMMAND_TIMEOUT, dispatch(&mut state, &mut effects, command))
            .await
            .unwrap_or(Err(WindowError::WindowUnavailable));
        let response = match result {
            Ok((reply, activate)) => {
                updates.send_if_modified(|published| {
                    if *published == state {
                        return false;
                    }
                    *published = state.clone();
                    true
                });
                if activate {
                    let _ = activation.send(());
                }
                Ok(reply)
            }
            Err(error) => Err(error),
        };
        channel
            .respond(WindowResponse {
                id,
                result: response,
            })
            .await?;
    }
}

async fn dispatch(
    state: &mut SessionState,
    effects: &mut DisplayEffects,
    command: WindowCommand,
) -> std::result::Result<(WindowReply, bool), WindowError> {
    match command {
        WindowCommand::Capture { panes } => {
            if panes.is_empty() || !panes.iter().all(|pane| state.contains(pane)) {
                return Err(WindowError::PaneChanged);
            }
            let capture = effects
                .capture
                .as_ref()
                .ok_or(WindowError::CaptureUnavailable)?;
            let frame = capture.capture(panes.clone()).await?;
            if frame.panes.is_empty() || !frame.panes.iter().all(|pane| panes.contains(pane)) {
                return Err(WindowError::PaneChanged);
            }
            if frame.width == 0 || frame.height == 0 || frame.png.is_empty() {
                return Err(WindowError::CaptureUnavailable);
            }
            Ok((
                WindowReply::Capture {
                    panes: frame.panes,
                    width: frame.width,
                    height: frame.height,
                    png: frame.png,
                },
                false,
            ))
        }
        WindowCommand::Browser { pane, command } => {
            if !state.contains(&pane) {
                return Err(WindowError::PaneChanged);
            }
            let update = match command.as_ref() {
                BrowserCommand::Update(config) => Some(config.clone()),
                _ => None,
            };
            let close = matches!(command.as_ref(), BrowserCommand::Close { .. });
            let reply = match effects.browser.as_mut() {
                Some(bridge) => bridge.command(&pane, *command).await,
                None => Err(octoii_core::browser::BrowserError::ClientUnavailable),
            };
            if matches!(reply, Ok(BrowserCommandReply::Ack)) {
                if let Some(update) = update {
                    state.update_browser(&pane, update);
                }
                if close {
                    state.close_browser(&pane);
                }
            }
            Ok((WindowReply::Browser(reply), false))
        }
        command => {
            let browser = match &command {
                WindowCommand::Open { block, .. } => block
                    .browser
                    .as_deref()
                    .map(|config| (block.pane.clone(), config.clone())),
                _ => None,
            };
            let mut candidate = state.clone();
            let result = candidate.apply(command)?;
            if let Some((pane, config)) = browser {
                let bridge = effects
                    .browser
                    .as_mut()
                    .ok_or(WindowError::WindowUnavailable)?;
                bridge
                    .mount(pane, config)
                    .await
                    .map_err(|_| WindowError::PaneChanged)?;
            }
            retain_browsers(&candidate, effects);
            *state = candidate;
            Ok(result)
        }
    }
}

fn retain_browsers(state: &SessionState, effects: &mut DisplayEffects) {
    if let Some(bridge) = effects.browser.as_mut() {
        bridge.retain(state.mounted_browsers());
    }
}
