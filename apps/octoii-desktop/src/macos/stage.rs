//! The native end of the resident display-server connection.

mod capture;

use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use octara::{
    App, AppError,
    module::{ModuleDispatcher, ModuleEvent, ModuleId},
    runtime::WindowId,
};
use octara_host_native::ShellFrames;
use octoii_client::desktop_reader::DesktopReader;
use octoii_client::ui_os::{
    AnchoredDraft, DisplayChannel, DisplayCommand, DisplayCredential, DisplayReply, DisplayRequest,
    DisplayResponse, PaneRef, SessionId, UiError, WorkbenchSnapshot, open_report, send_draft,
};
use octoii_ui::stage::DisplayMount;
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

type Reply = oneshot::Sender<Result<PreparedReply, UiError>>;

enum PreparedReply {
    Wire(DisplayReply),
    Capture(Box<capture::Frame>),
}

enum NativeEvent {
    Online,
    Offline,
    Volumes(WorkbenchSnapshot),
    Command {
        command: DisplayCommand,
        reply: Reply,
    },
    DraftFinished(Result<(), String>),
    OpenReportFinished(Result<(), String>),
}

enum UserAction {
    SendDraft(Arc<AnchoredDraft>),
    OpenReport { session: SessionId, target: String },
}

struct Worker {
    events: mpsc::Receiver<NativeEvent>,
    actions: mpsc::Sender<UserAction>,
    transcript_session: watch::Sender<Option<SessionId>>,
    stop: watch::Sender<()>,
}

struct PendingCapture {
    pane: PaneRef,
    reply: Reply,
    expires: Instant,
}

pub(super) struct StageHost {
    display: DisplayMount,
    start: Option<(PathBuf, PathBuf)>,
    worker: Option<Worker>,
    connected: bool,
    pending_capture: Option<PendingCapture>,
}

impl StageHost {
    pub(super) fn new(directory: PathBuf, daemon: PathBuf, display: DisplayMount) -> Self {
        Self {
            display,
            start: Some((directory, daemon)),
            worker: None,
            connected: false,
            pending_capture: None,
        }
    }

    pub(super) fn sync_selection(&self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        octoii_ui::stage::sync_selection(&self.display, app, window)
    }

    pub(super) fn tick(
        &mut self,
        app: &mut App,
        window: WindowId,
        frames: &ShellFrames<'_>,
        inspect_actions: bool,
    ) -> Result<Option<Duration>, AppError> {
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
        if inspect_actions {
            self.user_actions(app, window)?;
        }
        if let Some(worker) = &self.worker {
            let session = octoii_ui::workbench::selected_session(&self.display, app, window)?;
            worker.transcript_session.send_if_modified(|current| {
                let changed = *current != session;
                *current = session;
                changed
            });
        }
        if let Some(pending) = self.pending_capture.take() {
            if pending.reply.is_closed() {
                return Ok(None);
            }
            let stamp = frames.presented(window).map(|frame| frame.stamp);
            match capture::freeze(&self.display, app, window, stamp, &pending.pane) {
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
                    let _ = pending.reply.send(Err(UiError::CaptureUnavailable));
                }
                Err(error) => {
                    let _ = pending.reply.send(Err(error));
                }
            }
        }
        Ok(self.pending_capture.is_some().then_some(PRESENT_POLL))
    }

    fn user_actions(&self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        if let Some(draft) = octoii_ui::stage::take_submission(&self.display, app, window)?
            && !self.enqueue(UserAction::SendDraft(draft))
        {
            octoii_ui::stage::complete_submission(
                &self.display,
                app,
                window,
                Err(UiError::DisplayUnavailable.to_string()),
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
                Err(UiError::DisplayUnavailable.to_string()),
            )?;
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
                self.pending_capture = None;
                let error = UiError::DisplayUnavailable.to_string();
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
            NativeEvent::Command { command, reply } => {
                if reply.is_closed() {
                    return Ok(());
                }
                match command {
                    DisplayCommand::Capture { pane } => {
                        self.pending_capture = Some(PendingCapture {
                            pane,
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
                                    PreparedReply::Wire(result)
                                });
                        let _ = reply.send(result);
                    }
                }
            }
        }
        Ok(())
    }
}

impl Worker {
    fn start(
        directory: PathBuf,
        daemon: PathBuf,
        dispatcher: ModuleDispatcher,
    ) -> io::Result<Self> {
        let (events, receive) = mpsc::channel(QUEUE);
        let (actions, submit) = mpsc::channel(2);
        let (stop, stopped) = watch::channel(());
        let (transcript_session, selection) = watch::channel(None);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new()
            .name("octoii-display".into())
            .spawn(move || {
                runtime.block_on(run(
                    directory,
                    daemon,
                    WakeSender { events, dispatcher },
                    submit,
                    selection,
                    stopped,
                ));
            })?;
        Ok(Self {
            events: receive,
            actions,
            transcript_session,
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
    dispatcher: ModuleDispatcher,
}

impl WakeSender {
    async fn send(&self, event: NativeEvent) -> Result<(), UiError> {
        self.events
            .send(event)
            .await
            .map_err(|_| UiError::DisplayUnavailable)?;
        if let Err(octara::module::ModuleError::Cancelled) = self.dispatcher.emit(Wake) {
            return Err(UiError::DisplayUnavailable);
        }
        Ok(())
    }
}

async fn run(
    directory: PathBuf,
    daemon: PathBuf,
    sender: WakeSender,
    actions: mpsc::Receiver<UserAction>,
    selection: watch::Receiver<Option<SessionId>>,
    stop: watch::Receiver<()>,
) {
    tokio::select! {
        _ = read_volumes(&directory, &daemon, &sender, selection) => {},
        _ = run_display(&directory, &daemon, &sender, actions, stop) => {},
    }
}

async fn read_volumes(
    directory: &Path,
    daemon: &Path,
    sender: &WakeSender,
    mut selection: watch::Receiver<Option<SessionId>>,
) -> Result<(), UiError> {
    let mut tick = tokio::time::interval(VOLUME_REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut reader = None;
    let mut previous = WorkbenchSnapshot::default();
    loop {
        tokio::select! {
            _ = tick.tick() => {},
            changed = selection.changed() => changed.map_err(|_| UiError::DisplayUnavailable)?,
        }
        let transcript_session = *selection.borrow_and_update();
        let next = async {
            if reader.is_none() {
                reader = Some(DesktopReader::open_locked(directory, daemon)?);
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as u64);
            reader
                .as_ref()
                .expect("initialized reader")
                .workbench_with_transcripts(now, transcript_session)
                .await
        }
        .await
        .unwrap_or_else(|_| WorkbenchSnapshot {
            unavailable: true,
            ..WorkbenchSnapshot::default()
        });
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
            }
            while actions.try_recv().is_ok() {}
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

async fn connect(
    directory: &Path,
    daemon: &Path,
) -> Result<(DisplayChannel, DisplayCredential), UiError> {
    let ticket = timeout(REQUEST_TIMEOUT, read_ticket(directory, daemon))
        .await
        .map_err(|_| UiError::DisplayUnavailable)??;
    DisplayChannel::attach(directory, ticket)
        .await
        .map_err(|_| UiError::DisplayUnavailable)
}

async fn read_ticket(directory: &Path, daemon: &Path) -> Result<DisplayCredential, UiError> {
    let mut child = Command::new(daemon)
        .arg("--data-dir")
        .arg(directory)
        .arg("__ui-display-ticket")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| UiError::DisplayUnavailable)?;
    let mut output = child
        .stdout
        .take()
        .ok_or(UiError::DisplayUnavailable)?
        .take(33);
    let mut bytes = Vec::with_capacity(33);
    output
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| UiError::DisplayUnavailable)?;
    let success = child.wait().await.is_ok_and(|status| status.success());
    if !success {
        return Err(UiError::DisplayUnavailable);
    }
    let bytes = bytes.try_into().map_err(|_| UiError::DisplayUnavailable)?;
    Ok(DisplayCredential::new(bytes))
}

async fn serve(mut channel: DisplayChannel, sender: &WakeSender) -> Result<(), UiError> {
    loop {
        let DisplayRequest { id, command } = channel
            .next_request()
            .await
            .map_err(|_| UiError::DisplayUnavailable)?;
        let (reply, result) = oneshot::channel();
        sender.send(NativeEvent::Command { command, reply }).await?;
        let result = match timeout(REQUEST_TIMEOUT, result).await {
            Ok(Ok(Ok(PreparedReply::Wire(reply)))) => Ok(reply),
            Ok(Ok(Ok(PreparedReply::Capture(frame)))) => {
                tokio::task::spawn_blocking(move || frame.render())
                    .await
                    .unwrap_or(Err(UiError::CaptureUnavailable))
            }
            Ok(Ok(Err(error))) => Err(error),
            _ => Err(UiError::DisplayUnavailable),
        };
        channel
            .respond(DisplayResponse { id, result })
            .await
            .map_err(|_| UiError::DisplayUnavailable)?;
    }
}

async fn submit(
    directory: &Path,
    credential: &DisplayCredential,
    sender: &WakeSender,
    actions: &mut mpsc::Receiver<UserAction>,
) -> Result<(), UiError> {
    while let Some(action) = actions.recv().await {
        let result = match action {
            UserAction::SendDraft(draft) => {
                let result = send_draft(directory, credential, (*draft).clone())
                    .await
                    .map_err(|error| error.to_string());
                NativeEvent::DraftFinished(result)
            }
            UserAction::OpenReport { session, target } => {
                let result = open_report(directory, credential, session, target)
                    .await
                    .map_err(|error| error.to_string());
                NativeEvent::OpenReportFinished(result)
            }
        };
        sender.send(result).await?;
    }
    Ok(())
}
