//! The native end of the resident display-server connection.

mod capture;
#[cfg(all(test, target_arch = "aarch64"))]
mod frame_benchmark;

use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::live_entries::{self, HotRows, Selection as LiveSelection};
use super::terminal::{
    ControlAction, ControlState, FrameOutcome, TerminalMount, TerminalPresentation,
    TerminalSnapshot,
};
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use octara::{
    App, AppError,
    module::{ModuleDispatcher, ModuleEvent, ModuleId},
    runtime::WindowId,
};
use octara_host_native::ShellFrames;
use octoii_client::rpc::{
    AnchoredDraft, BlockPlacement, BlockTarget, OctoiiClient, PaneRef, RecordedFile,
    RpcClientError, RpcError, SessionId, TerminalHistory, TerminalTarget, WindowChannel,
    WindowCommand, WindowCredential, WindowError, WindowReply, WindowRequest, WindowResponse,
    WorkbenchSnapshot,
};
use octoii_client::scoped_reader::ScopedReader;
use octoii_core::TerminalKey;
use octoii_ui::stage::WindowMount;
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

const QUEUE: usize = 8;
const WAIT_FOR_PRESENT: Duration = Duration::from_secs(2);
const PRESENT_POLL: Duration = Duration::from_millis(16);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const RECONNECT_DELAY: Duration = Duration::from_secs(3);
const VOLUME_REFRESH: Duration = Duration::from_millis(750);

#[derive(Clone)]
struct Wake;

impl ModuleEvent for Wake {
    const MODULE: ModuleId = ModuleId("octoii.stage");
    const EVENT: &'static str = "wake";
}

type Reply = oneshot::Sender<Result<PreparedReply, WindowError>>;

enum PreparedReply {
    Wire(Box<WindowReply>),
    Capture(Box<capture::Frame>),
}

enum NativeEvent {
    Online,
    Offline,
    Volumes(WorkbenchSnapshot),
    EarlierTerminal {
        revision: u64,
        pane: PaneRef,
        before: u64,
        history: TerminalHistory,
    },
    TerminalDisconnected {
        revision: u64,
        pane: PaneRef,
    },
    TerminalControl {
        id: u64,
        state: ControlState,
    },
    Command {
        command: WindowCommand,
        reply: Reply,
    },
    DraftFinished(Result<(), String>),
    OpenReportFinished(Result<(), String>),
}

#[derive(Clone)]
struct TerminalUpdate {
    revision: u64,
    pane: PaneRef,
    snapshot: TerminalSnapshot,
    history: Arc<[String]>,
    next_before: Option<u64>,
}

enum UserAction {
    EarlierTerminal {
        revision: u64,
        pane: PaneRef,
        before: u64,
    },
    SendDraft(Arc<AnchoredDraft>),
    OpenReport {
        session: SessionId,
        target: String,
    },
    OpenDiff {
        session: SessionId,
        target: RecordedFile,
    },
}

struct Worker {
    events: mpsc::Receiver<NativeEvent>,
    terminal_updates: watch::Receiver<Option<TerminalUpdate>>,
    actions: mpsc::Sender<UserAction>,
    agent_sessions: watch::Sender<std::collections::BTreeSet<SessionId>>,
    live_selection: watch::Sender<LiveSelection>,
    terminal: watch::Sender<TerminalSelection>,
    controls: mpsc::Sender<ControlRequest>,
    stop: watch::Sender<()>,
}

struct PendingCapture {
    panes: Vec<PaneRef>,
    reply: Reply,
    expires: Instant,
}

pub(super) struct StageHost {
    display: WindowMount,
    start: Option<(PathBuf, PathBuf)>,
    worker: Option<Worker>,
    connected: bool,
    pending_capture: Option<PendingCapture>,
    terminal: TerminalMount,
    control: Option<ControlHandle>,
    next_control: u64,
}

#[derive(Clone, Default)]
struct TerminalSelection {
    revision: u64,
    pane: Option<PaneRef>,
    mount: Option<u64>,
}

struct ControlHandle {
    id: u64,
    mount: u64,
    keys: mpsc::Sender<Vec<TerminalKey>>,
    _stop: oneshot::Sender<()>,
}

struct ControlRequest {
    id: u64,
    pane: PaneRef,
    keys: mpsc::Receiver<Vec<TerminalKey>>,
    stop: oneshot::Receiver<()>,
}

impl StageHost {
    pub(super) fn new(
        directory: PathBuf,
        daemon: PathBuf,
        display: WindowMount,
        terminal: TerminalMount,
    ) -> Self {
        Self {
            display,
            start: Some((directory, daemon)),
            worker: None,
            connected: false,
            pending_capture: None,
            terminal,
            control: None,
            next_control: 0,
        }
    }

    pub(super) fn sync_selection(&self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        octoii_ui::stage::sync_selection(&self.display, app, window)
    }

    pub(super) fn tick(
        &mut self,
        app: &mut App,
        window: Option<WindowId>,
        frames: &ShellFrames<'_>,
        inspect_actions: bool,
    ) -> Result<Option<Duration>, AppError> {
        let Some(window) = window else {
            self.control = None;
            if let Some(worker) = &self.worker {
                worker.terminal.send_if_modified(|current| {
                    if current.pane.take().is_none() {
                        return false;
                    }
                    current.mount = None;
                    current.revision = current.revision.wrapping_add(1);
                    true
                });
            }
            return Ok(None);
        };
        if let Some((directory, daemon)) = self.start.take() {
            match Worker::start(directory, daemon, app.runtime().module_dispatcher()) {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => eprintln!("octoii-desktop: display connection unavailable: {error}"),
            }
        }
        while let Some(event) = self
            .worker
            .as_mut()
            .and_then(|worker| worker.events.try_recv().ok())
        {
            self.event(app, window, event)?;
        }
        let update = self.worker.as_mut().and_then(|worker| {
            if worker.terminal_updates.has_changed().unwrap_or(false) {
                worker.terminal_updates.borrow_and_update().clone()
            } else {
                None
            }
        });
        if let Some(update) = update {
            self.apply_terminal_update(app, window, update)?;
        }
        if let Some(worker) = &self.worker {
            let live = octoii_ui::workbench::selected_entries(&self.display, app, window)?;
            worker.live_selection.send_if_modified(|current| {
                if current.as_ref().map(|(instance, _)| instance)
                    == live.as_ref().map(|(instance, _)| instance)
                {
                    return false;
                }
                *current = live;
                true
            });
            let pane = octoii_ui::stage::active_terminal_pane(&self.display, app, window)?;
            let mount = pane
                .as_ref()
                .and_then(|pane| self.terminal.id(window, pane));
            if worker.terminal.send_if_modified(|current| {
                let identity = |pane: &PaneRef| (pane.block, pane.owner);
                if current.pane.as_ref().map(identity) == pane.as_ref().map(identity)
                    && current.mount == mount
                {
                    return false;
                }
                current.revision = current.revision.wrapping_add(1);
                current.pane = pane;
                current.mount = mount;
                true
            }) && let Some(control) = self.control.take()
            {
                self.terminal
                    .control_state(app, window, control.mount, ControlState::Observer)?;
            }
            let mut sessions = octoii_ui::stage::agent_sessions(&self.display, app, window)?;
            sessions.extend(octoii_ui::workbench::selected_session(
                &self.display,
                app,
                window,
            )?);
            worker.agent_sessions.send_if_modified(|current| {
                if *current == sessions {
                    return false;
                }
                *current = sessions;
                true
            });
        }
        if inspect_actions {
            self.user_actions(app, window)?;
            self.terminal_actions(app, window)?;
        }
        if let Some(pending) = self.pending_capture.take() {
            if pending.reply.is_closed() {
                return Ok(None);
            }
            let stamp = frames.presented(window).map(|frame| frame.stamp);
            match capture::freeze(&self.display, app, window, stamp, &pending.panes) {
                Ok(Some(frame)) => {
                    let _ = pending
                        .reply
                        .send(Ok(PreparedReply::Capture(Box::new(frame))));
                }
                Ok(None) if Instant::now() < pending.expires => {
                    self.pending_capture = Some(pending);
                }
                Ok(None) => {
                    if cfg!(debug_assertions) {
                        eprintln!(
                            "octoii-desktop: Stage capture: no committed pane frame became available"
                        );
                    }
                    let _ = pending.reply.send(Err(WindowError::CaptureUnavailable));
                }
                Err(error) => {
                    let _ = pending.reply.send(Err(error));
                }
            }
        }
        Ok(self.pending_capture.is_some().then_some(PRESENT_POLL))
    }

    fn terminal_actions(&mut self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        let Some(worker) = &self.worker else {
            return Ok(());
        };
        let selection = worker.terminal.borrow().clone();
        let (Some(pane), Some(mount)) = (selection.pane, selection.mount) else {
            return Ok(());
        };
        match self.terminal.take_control_action(app, window, mount)? {
            Some(ControlAction::Acquire) => {
                self.control = None;
                self.next_control = self.next_control.wrapping_add(1);
                let id = self.next_control;
                let (keys, keys_rx) = mpsc::channel(32);
                let (stop, stopped) = oneshot::channel();
                if self.connected
                    && worker
                        .controls
                        .try_send(ControlRequest {
                            id,
                            pane,
                            keys: keys_rx,
                            stop: stopped,
                        })
                        .is_ok()
                {
                    self.control = Some(ControlHandle {
                        id,
                        mount,
                        keys,
                        _stop: stop,
                    });
                } else {
                    self.terminal.control_state(
                        app,
                        window,
                        mount,
                        ControlState::Failed(WindowError::WindowUnavailable.to_string()),
                    )?;
                }
            }
            Some(ControlAction::Stop) => self.control = None,
            Some(ControlAction::Input(keys)) => {
                if let Some(control) = &self.control
                    && control.mount == mount
                    && let Err(error) = control.keys.try_send(keys)
                {
                    self.control = None;
                    let message = match error {
                        mpsc::error::TrySendError::Full(_) => "Terminal input queue is full".into(),
                        mpsc::error::TrySendError::Closed(_) => {
                            WindowError::TerminalControlLost.to_string()
                        }
                    };
                    self.terminal.control_state(
                        app,
                        window,
                        mount,
                        ControlState::Failed(message),
                    )?;
                }
            }
            None => {}
        }
        Ok(())
    }

    fn user_actions(&self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        if let Some(draft) = octoii_ui::stage::take_submission(&self.display, app, window)?
            && !self.enqueue(UserAction::SendDraft(draft))
        {
            octoii_ui::stage::complete_submission(
                &self.display,
                app,
                window,
                Err(WindowError::WindowUnavailable.to_string()),
            )?;
        }
        if let Some((session, target)) =
            octoii_ui::workbench::take_open_report(&self.display, app, window)?
            && !self.enqueue(UserAction::OpenReport { session, target })
        {
            octoii_ui::workbench::complete_open_report(
                &self.display,
                app,
                window,
                Err(WindowError::WindowUnavailable.to_string()),
            )?;
        }
        if let Some((session, target)) =
            octoii_ui::workbench::take_open_diff(&self.display, app, window)?
        {
            let _ = self.enqueue(UserAction::OpenDiff { session, target });
        }
        if let Some(worker) = &self.worker {
            let selection = worker.terminal.borrow().clone();
            if let Some(pane) = selection.pane
                && let Some(before) = self.terminal.take_earlier(app, window, &pane)?
            {
                let _ = self.enqueue(UserAction::EarlierTerminal {
                    revision: selection.revision,
                    pane,
                    before,
                });
            }
        }
        Ok(())
    }

    fn enqueue(&self, action: UserAction) -> bool {
        self.connected
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.actions.try_send(action).is_ok())
    }

    fn event(
        &mut self,
        app: &mut App,
        window: WindowId,
        event: NativeEvent,
    ) -> Result<(), AppError> {
        match event {
            NativeEvent::Online => self.connected = true,
            NativeEvent::Offline => {
                self.connected = false;
                if let Some(control) = self.control.take() {
                    self.terminal.control_state(
                        app,
                        window,
                        control.mount,
                        ControlState::Failed(WindowError::WindowUnavailable.to_string()),
                    )?;
                }
                self.pending_capture = None;
                let error = WindowError::WindowUnavailable.to_string();
                octoii_ui::stage::complete_submission(
                    &self.display,
                    app,
                    window,
                    Err(error.clone()),
                )?;
                octoii_ui::workbench::complete_open_report(&self.display, app, window, Err(error))?;
            }
            NativeEvent::DraftFinished(result) => {
                octoii_ui::stage::complete_submission(&self.display, app, window, result)?
            }
            NativeEvent::OpenReportFinished(result) => {
                octoii_ui::workbench::complete_open_report(&self.display, app, window, result)?
            }
            NativeEvent::Volumes(snapshot) => {
                octoii_ui::workbench::update(&self.display, app, window, snapshot)?;
            }
            NativeEvent::EarlierTerminal {
                revision,
                pane,
                before,
                history,
            } => {
                if self.worker.as_ref().is_some_and(|worker| {
                    let current = worker.terminal.borrow();
                    current.revision == revision && current.mount == self.terminal.id(window, &pane)
                }) {
                    self.terminal
                        .earlier_page(app, window, &pane, before, history)?;
                }
            }
            NativeEvent::TerminalDisconnected { revision, pane } => {
                self.apply_terminal_update(
                    app,
                    window,
                    TerminalUpdate {
                        revision,
                        pane,
                        snapshot: TerminalSnapshot::NeedsRejoin,
                        history: Arc::from([]),
                        next_before: None,
                    },
                )?;
            }
            NativeEvent::TerminalControl { id, state } => {
                if let Some(control) = &self.control
                    && control.id == id
                {
                    self.terminal
                        .control_state(app, window, control.mount, state.clone())?;
                    if state != ControlState::Active {
                        self.control = None;
                    }
                }
            }
            NativeEvent::Command { command, reply } => {
                if reply.is_closed() {
                    return Ok(());
                }
                match command {
                    WindowCommand::Capture { panes } => {
                        self.pending_capture = Some(PendingCapture {
                            panes,
                            reply,
                            expires: Instant::now() + WAIT_FOR_PRESENT,
                        });
                    }
                    command => {
                        let result =
                            octoii_ui::stage::display_command(&self.display, app, window, command)
                                .map(|(result, focus)| {
                                    if focus && let Some(main) = MainThreadMarker::new() {
                                        let native = NSApplication::sharedApplication(main);
                                        native.unhide(None);
                                        native.activate();
                                    }
                                    PreparedReply::Wire(Box::new(result))
                                });
                        let _ = reply.send(result);
                    }
                }
            }
        }
        Ok(())
    }
    fn apply_terminal_update(
        &mut self,
        app: &mut App,
        window: WindowId,
        update: TerminalUpdate,
    ) -> Result<(), AppError> {
        let Some(worker) = &self.worker else {
            return Ok(());
        };
        let current = worker.terminal.borrow();
        if current.revision != update.revision
            || current.mount != self.terminal.id(window, &update.pane)
        {
            return Ok(());
        }
        drop(current);
        if update.snapshot == TerminalSnapshot::NeedsRejoin
            && let Some(control) = self.control.take()
        {
            self.terminal.control_state(
                app,
                window,
                control.mount,
                ControlState::Failed(WindowError::TerminalControlLost.to_string()),
            )?;
        }
        self.terminal.update(
            app,
            window,
            &update.pane,
            update.snapshot,
            update.history,
            update.next_before,
        )
    }
}

impl Worker {
    fn start(
        directory: PathBuf,
        daemon: PathBuf,
        dispatcher: ModuleDispatcher,
    ) -> io::Result<Self> {
        let (events, receive) = mpsc::channel(QUEUE);
        let (terminal_updates, updates) = watch::channel(None);
        let (actions, submit) = mpsc::channel(2);
        let (stop, stopped) = watch::channel(());
        let (agent_sessions, selection) = watch::channel(Default::default());
        let (live_selection, entries) = watch::channel(None);
        let (terminal, terminal_selection) = watch::channel(TerminalSelection::default());
        let (controls, control_requests) = mpsc::channel(2);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new()
            .name("octoii-display".into())
            .spawn(move || {
                runtime.block_on(run(
                    directory,
                    daemon,
                    WakeSender {
                        events,
                        terminal_updates,
                        dispatcher,
                    },
                    submit,
                    Selections {
                        session: selection,
                        entries,
                        terminal: TerminalSession {
                            selection: terminal_selection,
                            controls: control_requests,
                        },
                    },
                    stopped,
                ));
            })?;
        Ok(Self {
            events: receive,
            terminal_updates: updates,
            actions,
            agent_sessions,
            live_selection,
            terminal,
            controls,
            stop,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}

struct WakeSender {
    events: mpsc::Sender<NativeEvent>,
    terminal_updates: watch::Sender<Option<TerminalUpdate>>,
    dispatcher: ModuleDispatcher,
}

impl WakeSender {
    async fn send(&self, event: NativeEvent) -> Result<(), WindowError> {
        self.events
            .send(event)
            .await
            .map_err(|_| WindowError::WindowUnavailable)?;
        if let Err(octara::module::ModuleError::Cancelled) = self.dispatcher.emit(Wake) {
            return Err(WindowError::WindowUnavailable);
        }
        Ok(())
    }

    fn publish_terminal(&self, update: TerminalUpdate) -> Result<(), WindowError> {
        // A painted grid replaces its predecessor. Keep it out of the reliable
        // command queue so a busy window cannot stall the VT socket decoder.
        self.terminal_updates
            .send(Some(update))
            .map_err(|_| WindowError::WindowUnavailable)?;
        if let Err(octara::module::ModuleError::Cancelled) = self.dispatcher.emit(Wake) {
            return Err(WindowError::WindowUnavailable);
        }
        Ok(())
    }
}

async fn run(
    directory: PathBuf,
    daemon: PathBuf,
    sender: WakeSender,
    actions: mpsc::Receiver<UserAction>,
    selection: Selections,
    stop: watch::Receiver<()>,
) {
    let (publish, rows) = watch::channel(None);
    let live = LiveSession {
        selection: selection.entries,
        publish,
    };
    tokio::select! {
        _ = read_volumes(&directory, &daemon, &sender, selection.session, rows) => {},
        _ = run_display(&directory, &daemon, &sender, actions, selection.terminal, live, stop) => {},
    }
}

struct Selections {
    session: watch::Receiver<std::collections::BTreeSet<SessionId>>,
    entries: watch::Receiver<LiveSelection>,
    terminal: TerminalSession,
}

struct TerminalSession {
    selection: watch::Receiver<TerminalSelection>,
    controls: mpsc::Receiver<ControlRequest>,
}

struct LiveSession {
    selection: watch::Receiver<LiveSelection>,
    publish: watch::Sender<Option<HotRows>>,
}

async fn read_volumes(
    directory: &Path,
    daemon: &Path,
    sender: &WakeSender,
    mut selection: watch::Receiver<std::collections::BTreeSet<SessionId>>,
    mut hot: watch::Receiver<Option<HotRows>>,
) -> Result<(), WindowError> {
    let mut tick = tokio::time::interval(VOLUME_REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut reader = None;
    let mut previous = WorkbenchSnapshot::default();
    let mut baseline = WorkbenchSnapshot::default();
    loop {
        let refresh = tokio::select! {
            _ = tick.tick() => true,
            changed = selection.changed() => { changed.map_err(|_| WindowError::WindowUnavailable)?; true },
            changed = hot.changed() => { changed.map_err(|_| WindowError::WindowUnavailable)?; false },
        };
        if refresh {
            let agent_sessions = selection.borrow_and_update().clone();
            baseline = async {
                if reader.is_none() {
                    reader = Some(ScopedReader::open_locked(directory, daemon)?);
                }
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_millis() as u64);
                reader
                    .as_ref()
                    .expect("initialized reader")
                    .workbench_with_entries(now, &agent_sessions)
                    .await
            }
            .await
            .unwrap_or_else(|_| WorkbenchSnapshot {
                unavailable: true,
                ..WorkbenchSnapshot::default()
            });
        }
        let mut next = baseline.clone();
        if let Some(hot) = &*hot.borrow_and_update() {
            hot.merge(&mut next);
        }
        if next != previous {
            sender.send(NativeEvent::Volumes(next.clone())).await?;
            previous = next;
        }
    }
}

async fn run_display(
    directory: &Path,
    daemon: &Path,
    sender: &WakeSender,
    mut actions: mpsc::Receiver<UserAction>,
    mut terminal: TerminalSession,
    mut live: LiveSession,
    mut stop: watch::Receiver<()>,
) {
    loop {
        let connected = tokio::select! {
            _ = stop.changed() => return,
            result = connect(directory, daemon) => result,
        };
        if let Ok((channel, credential)) = connected {
            if sender.send(NativeEvent::Online).await.is_err() {
                return;
            }
            tokio::select! {
                _ = stop.changed() => return,
                _ = serve(channel, sender) => {},
                _ = submit(directory, &credential, sender, &mut actions) => {},
                _ = observe_terminal(directory, &credential, sender, &mut terminal.selection) => {},
                _ = control_terminal(directory, &credential, sender, &mut terminal.controls) => {},
                _ = live_entries::follow(directory, &credential, &mut live.selection, &live.publish) => {},
            }
            live.publish.send_replace(None);
            while actions.try_recv().is_ok() {}
            while terminal.controls.try_recv().is_ok() {}
            if sender.send(NativeEvent::Offline).await.is_err() {
                return;
            }
        }
        tokio::select! {
            _ = stop.changed() => return,
            _ = tokio::time::sleep(RECONNECT_DELAY) => {},
        }
    }
}

async fn control_terminal(
    directory: &Path,
    credential: &WindowCredential,
    sender: &WakeSender,
    requests: &mut mpsc::Receiver<ControlRequest>,
) -> Result<(), WindowError> {
    while let Some(ControlRequest {
        id,
        pane,
        mut keys,
        mut stop,
    }) = requests.recv().await
    {
        let result = tokio::select! {
            biased;
            _ = &mut stop => continue,
            result = async {
                let mut controller = OctoiiClient::window(directory, credential).control_terminal( pane).await?;
                sender.send(NativeEvent::TerminalControl { id, state: ControlState::Active })
                    .await
                    .map_err(|_| RpcClientError::Remote(Box::new(RpcError::Window(WindowError::WindowUnavailable))))?;
                loop {
                    tokio::select! {
                        biased;
                        result = controller.closed() => {
                            result?;
                            return Err(RpcClientError::Remote(Box::new(RpcError::Window(WindowError::TerminalControlLost))));
                        }
                        batch = keys.recv() => {
                            let Some(batch) = batch else { return Ok(()); };
                            controller.send_keys(batch).await?;
                        }
                    }
                }
            } => result,
        };
        if let Err(error) = result {
            sender
                .send(NativeEvent::TerminalControl {
                    id,
                    state: ControlState::Failed(error.to_string()),
                })
                .await?;
        }
    }
    Ok(())
}

async fn observe_terminal(
    directory: &Path,
    credential: &WindowCredential,
    sender: &WakeSender,
    selection: &mut watch::Receiver<TerminalSelection>,
) -> Result<(), WindowError> {
    loop {
        let selected = selection.borrow_and_update().clone();
        if let Some(pane) = selected.pane {
            tokio::select! {
                biased;
                changed = selection.changed() => {
                    changed.map_err(|_| WindowError::WindowUnavailable)?;
                    continue;
                }
                _ = terminal_frames(directory, credential, sender, &pane, selected.revision) => {},
            }
            sender.terminal_updates.send_replace(None);
            sender
                .send(NativeEvent::TerminalDisconnected {
                    revision: selected.revision,
                    pane,
                })
                .await?;
            tokio::select! {
                changed = selection.changed() => changed.map_err(|_| WindowError::WindowUnavailable)?,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {},
            }
        } else {
            selection
                .changed()
                .await
                .map_err(|_| WindowError::WindowUnavailable)?;
        }
    }
}

async fn terminal_frames(
    directory: &Path,
    credential: &WindowCredential,
    sender: &WakeSender,
    pane: &PaneRef,
    revision: u64,
) -> Result<(), WindowError> {
    let mut feed = OctoiiClient::window(directory, credential)
        .observe_terminal(TerminalTarget::Pane(pane.clone()))
        .await
        .map_err(|_| WindowError::WindowUnavailable)?;
    let mut terminal = TerminalPresentation::start(&feed.attachment)
        .map_err(|_| WindowError::WindowUnavailable)?;
    let fence = terminal.fence();
    sender.publish_terminal(TerminalUpdate {
        revision,
        pane: pane.clone(),
        snapshot: terminal.snapshot(),
        history: Arc::from([]),
        next_before: None,
    })?;
    let client = OctoiiClient::window(directory, credential);
    let scrollback = client.terminal_history(pane.clone(), u64::MAX, 64);
    tokio::pin!(scrollback);
    let mut history = Vec::new();
    let mut next_before = None;
    let mut load_history = true;
    let mut render = tokio::time::interval(PRESENT_POLL);
    render.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = false;
    loop {
        let frame = feed.next_frame();
        tokio::pin!(frame);
        // Keep the in-progress socket read across paint ticks. A frame can
        // arrive in multiple chunks.
        let frame = loop {
            tokio::select! {
                _ = render.tick() => {
                    if dirty {
                        let local = terminal.scrollback(u64::MAX, 128).into_iter()
                            .flat_map(|page| page.lines).map(|line| line.text);
                        let history: Arc<[_]> = history.iter().cloned().chain(local).collect();
                        sender.publish_terminal(TerminalUpdate { revision, pane: pane.clone(), snapshot: terminal.snapshot(), history, next_before })?;
                        dirty = false;
                    }
                }
                result = &mut scrollback, if load_history => {
                    load_history = false;
                    if let Ok(page) = result {
                        history = page.lines;
                        next_before = page.next_before;
                        dirty = true;
                    }
                }
                frame = &mut frame => break frame,
            }
        };
        let Some(frame) = frame.map_err(|_| WindowError::WindowUnavailable)? else {
            return Ok(());
        };
        match terminal.apply(&fence, &frame) {
            FrameOutcome::Applied => dirty = true,
            FrameOutcome::Stale => {}
            FrameOutcome::NeedsRejoin => return Ok(()),
        }
    }
}

async fn connect(
    directory: &Path,
    daemon: &Path,
) -> Result<(WindowChannel, WindowCredential), WindowError> {
    let ticket = timeout(REQUEST_TIMEOUT, read_ticket(directory, daemon))
        .await
        .map_err(|_| WindowError::WindowUnavailable)??;
    OctoiiClient::window(directory, &ticket)
        .attach_window()
        .await
        .map_err(|_| WindowError::WindowUnavailable)
}

async fn read_ticket(directory: &Path, daemon: &Path) -> Result<WindowCredential, WindowError> {
    let mut child = Command::new(daemon)
        .arg("--data-dir")
        .arg(directory)
        .arg("__window-ticket")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| WindowError::WindowUnavailable)?;
    let mut output = child
        .stdout
        .take()
        .ok_or(WindowError::WindowUnavailable)?
        .take(33);
    let mut bytes = Vec::with_capacity(33);
    output
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| WindowError::WindowUnavailable)?;
    let success = child.wait().await.is_ok_and(|status| status.success());
    if !success {
        return Err(WindowError::WindowUnavailable);
    }
    let bytes = bytes
        .try_into()
        .map_err(|_| WindowError::WindowUnavailable)?;
    Ok(WindowCredential::new(bytes))
}

async fn serve(mut channel: WindowChannel, sender: &WakeSender) -> Result<(), WindowError> {
    loop {
        let WindowRequest { id, command } = channel
            .next_request()
            .await
            .map_err(|_| WindowError::WindowUnavailable)?;
        let (reply, result) = oneshot::channel();
        sender.send(NativeEvent::Command { command, reply }).await?;
        let result = match timeout(REQUEST_TIMEOUT, result).await {
            Ok(Ok(Ok(PreparedReply::Wire(reply)))) => Ok(*reply),
            Ok(Ok(Ok(PreparedReply::Capture(frame)))) => {
                tokio::task::spawn_blocking(move || frame.render())
                    .await
                    .unwrap_or(Err(WindowError::CaptureUnavailable))
            }
            Ok(Ok(Err(error))) => Err(error),
            _ => Err(WindowError::WindowUnavailable),
        };
        channel
            .respond(WindowResponse { id, result })
            .await
            .map_err(|_| WindowError::WindowUnavailable)?;
    }
}

async fn submit(
    directory: &Path,
    credential: &WindowCredential,
    sender: &WakeSender,
    actions: &mut mpsc::Receiver<UserAction>,
) -> Result<(), WindowError> {
    while let Some(action) = actions.recv().await {
        let result = match action {
            UserAction::EarlierTerminal {
                revision,
                pane,
                before,
            } => {
                if let Ok(history) = OctoiiClient::window(directory, credential)
                    .terminal_history(pane.clone(), before, 64)
                    .await
                {
                    sender
                        .send(NativeEvent::EarlierTerminal {
                            revision,
                            pane,
                            before,
                            history,
                        })
                        .await?;
                }
                continue;
            }
            UserAction::SendDraft(draft) => {
                let result = OctoiiClient::window(directory, credential)
                    .send_draft((*draft).clone())
                    .await
                    .map_err(|error| error.to_string());
                NativeEvent::DraftFinished(result)
            }
            UserAction::OpenDiff { session, target } => {
                let result = OctoiiClient::window(directory, credential)
                    .open_block(session, BlockTarget::Diff(target), BlockPlacement::Replace)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string());
                NativeEvent::OpenReportFinished(result)
            }
            UserAction::OpenReport { session, target } => {
                let result = OctoiiClient::window(directory, credential)
                    .open_block(
                        session,
                        BlockTarget::Artifact(target),
                        BlockPlacement::Replace,
                    )
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string());
                NativeEvent::OpenReportFinished(result)
            }
        };
        sender.send(result).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_inspect::HeadlessDriver;

    #[test]
    fn latest_terminal_screen_can_progress_with_a_full_command_queue() {
        let driver = HeadlessDriver::default();
        let (events, mut commands) = mpsc::channel(1);
        assert!(events.try_send(NativeEvent::Online).is_ok());
        let (terminal_updates, mut updates) = watch::channel(None);
        let sender = WakeSender {
            events,
            terminal_updates,
            dispatcher: driver.app().runtime().module_dispatcher(),
        };
        let pane: PaneRef = serde_json::from_value(serde_json::json!({
            "block": { "session_id": vec![1; 16], "id": vec![2; 16] },
            "kind": { "terminal": vec![3; 16] },
            "owner": { "proc_id": vec![3; 16], "instance_gen": 1 },
            "source_cursor": { "volume": vec![4; 16], "epoch": 1, "seq": 1, "key_epoch": 1, "head_hash": vec![0; 32] },
            "recorded": null,
        })).unwrap();
        for revision in 1..=32 {
            sender
                .publish_terminal(TerminalUpdate {
                    revision,
                    pane: pane.clone(),
                    snapshot: TerminalSnapshot::NeedsRejoin,
                    history: Arc::from([]),
                    next_before: None,
                })
                .unwrap();
        }
        assert_eq!(updates.borrow_and_update().as_ref().unwrap().revision, 32);
        assert!(matches!(commands.try_recv().unwrap(), NativeEvent::Online));
    }
}
