//! The native end of the resident display-server connection.

mod browser_ui;
mod capture;
#[cfg(all(test, target_arch = "aarch64"))]
mod frame_benchmark;

use std::{
    cell::RefCell,
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::browser::BrowserMount;
use super::live_entries::{self, HotRows, Selection as LiveSelection};
use super::terminal::{
    ControlAction, ControlState, FrameOutcome, TerminalMount, TerminalPresentation,
    TerminalSnapshot,
};
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use octara::{
    App, AppError, Redacted,
    module::{ModuleDispatcher, ModuleEvent, ModuleId},
    runtime::WindowId,
};
use octara_host_native::ShellFrames;
use octara_modules::biometrics::{Authenticate, Authentication};
use octara_modules::notifications::{LocalNotification, NotificationSound, ScheduleNotification};
use octara_modules::picker::{PickFiles, PickedFile};
use octoii_client::rpc::{
    AnchoredDraft, BlockPlacement, BlockTarget, ComposerAttachment, ModelInfo, ModelSelection,
    OctoiiClient, PaneRef, RpcClientError, RpcError, SessionId, TerminalHistory, TerminalTarget,
    WindowAction, WindowChannel, WindowCommand, WindowCredential, WindowError, WindowReply,
    WindowRequest, WindowResponse, WindowSnapshot,
};
use octoii_client::scoped_reader::ScopedReader;
use octoii_core::{
    DispatchId, DriverKind, ProcInstance, ProcRecord, ProcRef, SendReceipt, Syscall, SyscallReply,
    TerminalActivityFrame, TerminalKey, WorkspaceId,
    browser::BrowserRequest,
    schedule::{ScheduleReply, ScheduleRequest, ScheduleRunStatus, ScheduleTarget, ScheduleView},
};
use octoii_ui::{
    approval::{
        HostSecuritySurface, mount_security_surface, security_active, security_surface_matches,
    },
    chrome::{self, Intent, ToolCall, WindowMount},
    model::{NewPaneKind, RunMode, WorkspacePrefs},
};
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
const NOTIFICATION_INTERVAL: Duration = Duration::from_secs(5);
const MAX_REMINDER_RUNS: usize = 4096;
const REMINDER_NOTIFICATION_ID: &str = "schedule-reminders";

#[derive(Clone)]
struct Wake;

impl ModuleEvent for Wake {
    const MODULE: ModuleId = ModuleId("octoii.window");
    const EVENT: &'static str = "wake";
}

type Reply = oneshot::Sender<Result<PreparedReply, WindowError>>;

enum PreparedReply {
    Wire(Box<WindowReply>),
    Capture(Box<capture::Frame>),
}

enum NativeEvent {
    Online,
    SettingsCredential(WindowCredential),
    Offline,
    BrowserCited {
        pane: PaneRef,
        handle: octoii_core::browser::BrowserHandle,
        request_id: u64,
        result: Result<AnchoredDraft, String>,
    },
    ToolFinished {
        window: WindowId,
        id: u64,
        result: Result<SyscallReply, String>,
    },
    Schedules {
        rows: Vec<ScheduleView>,
        now_ms: u64,
        reminders: Option<ReminderBatch>,
    },
    TerminalActivity {
        lease: Arc<AtomicBool>,
        frame: TerminalActivityFrame,
    },
    TerminalActivityEnded(Arc<AtomicBool>),
    Volumes(WindowSnapshot),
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
    SendFinished {
        instance: ProcInstance,
        result: Result<(), String>,
    },
    ConfigureFinished {
        window: WindowId,
        instance: ProcInstance,
        mode: RunMode,
        result: Result<(), String>,
    },
    ModelFinished {
        window: WindowId,
        instance: ProcInstance,
        result: Result<Option<ModelInfo>, String>,
        remember: bool,
    },
    Notice(String),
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
    Browser(BrowserRequest),
    BrowserCite {
        pane: PaneRef,
        handle: octoii_core::browser::BrowserHandle,
        target: ProcInstance,
        request_id: u64,
        citation: octoii_client::browser::BrowserCitation,
    },
    Tool {
        window: WindowId,
        call: ToolCall,
    },
    EarlierTerminal {
        revision: u64,
        pane: PaneRef,
        before: u64,
    },
    SendDraft(Arc<AnchoredDraft>),
    Send {
        instance: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    },
    CancelTurn {
        instance: ProcInstance,
        dispatch: DispatchId,
    },
    Configure {
        window: WindowId,
        instance: ProcInstance,
        mode: RunMode,
    },
    Model {
        window: WindowId,
        instance: ProcInstance,
        selection: Option<ModelSelection>,
    },
    Open {
        session: SessionId,
        target: BlockTarget,
        place: BlockPlacement,
    },
    NewSession {
        workspace: WorkspaceId,
        cwd: Option<String>,
        prefs: WorkspacePrefs,
    },
}

struct Worker {
    events: mpsc::Receiver<NativeEvent>,
    terminal_updates: watch::Receiver<Option<TerminalUpdate>>,
    actions: mpsc::Sender<UserAction>,
    follow: watch::Sender<bool>,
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

struct FullConfirmation {
    window: WindowId,
    action: UserAction,
    surface: HostSecuritySurface,
    result: oneshot::Receiver<bool>,
}

pub(super) struct DesktopHost {
    display: WindowMount,
    directory: PathBuf,
    daemon: PathBuf,
    window: Option<WindowId>,
    worker: Option<Worker>,
    connected: bool,
    foreground: bool,
    activity: Option<Arc<AtomicBool>>,
    next_notification: Duration,
    next_reminder: Duration,
    pending_reminders: Option<ReminderBatch>,
    pending_capture: Option<PendingCapture>,
    pending_send: Option<(WindowId, ProcInstance)>,
    attachment_pick: Option<AttachmentPick>,
    pending_configure: Option<(WindowId, ProcInstance, RunMode)>,
    full_confirmation: Option<FullConfirmation>,
    require_biometrics: bool,
    terminal: TerminalMount,
    browser: BrowserMount,
    browser_tasks: browser_ui::BrowserTasks,
    control: Option<ControlHandle>,
    next_control: u64,
    settings: Option<super::settings::SettingsHost>,
    appearance: super::settings::Applied,
}

type PickResult = Result<Vec<ComposerAttachment>, String>;

fn read_attachments(files: Vec<PickedFile>) -> PickResult {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};

    // The platform picker supplies only the user's selected paths. Open once
    // without following final symlinks or blocking on special files.
    if files.len() > ComposerAttachment::MAX_COUNT {
        return Err("Choose at most eight attachments.".into());
    }
    let mut remaining = ComposerAttachment::MAX_TOTAL_BYTES;
    files
        .into_iter()
        .map(|selected| {
            let path = selected
                .path
                .ok_or("The selected file has no local path.")?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(|_| "The selected regular file could not be opened.")?;
            let metadata = file
                .metadata()
                .map_err(|_| "The selected file could not be checked.")?;
            if !metadata.is_file() {
                return Err("Only regular files can be attached.".into());
            }
            if metadata.len() > remaining as u64 {
                return Err("Attachments must fit within 8 MiB in total.".into());
            }
            let mut bytes = Vec::new();
            file.take(remaining as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "The selected file could not be read.")?;
            remaining = remaining
                .checked_sub(bytes.len())
                .ok_or("Attachments must fit within 8 MiB in total.")?;
            ComposerAttachment::new(selected.name, bytes).map_err(String::from)
        })
        .collect()
}

struct AttachmentPick {
    window: WindowId,
    instance: ProcInstance,
    result: Rc<RefCell<Option<PickResult>>>,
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

impl DesktopHost {
    pub(super) fn new(
        directory: PathBuf,
        daemon: PathBuf,
        display: WindowMount,
        terminal: TerminalMount,
        browser: BrowserMount,
        require_biometrics: bool,
    ) -> Self {
        Self {
            display,
            directory,
            daemon,
            window: None,
            worker: None,
            connected: false,
            foreground: false,
            activity: None,
            next_notification: Duration::ZERO,
            next_reminder: Duration::ZERO,
            pending_reminders: None,
            pending_capture: None,
            pending_send: None,
            attachment_pick: None,
            pending_configure: None,
            full_confirmation: None,
            require_biometrics,
            terminal,
            browser,
            browser_tasks: browser_ui::BrowserTasks::default(),
            control: None,
            next_control: 0,
            settings: None,
            appearance: super::settings::Applied::default(),
        }
    }

    pub(super) fn with_settings(mut self, settings: super::settings::SettingsHost) -> Self {
        self.settings = Some(settings);
        self
    }

    pub(super) fn sync_selection(&self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        octoii_ui::chrome::sync_selection(&self.display, app, window)
    }

    fn bind_window(&mut self, app: &mut App, window: Option<WindowId>) -> Result<(), AppError> {
        if self.window == window {
            return Ok(());
        }
        self.worker = None;
        self.attachment_pick = None;
        if let Some(settings) = &self.settings {
            settings.set_credential(None);
        }
        if let Some(previous) = self.window.filter(|id| app.runtime().window(*id).is_some()) {
            self.event(app, previous, NativeEvent::Offline)?;
        } else {
            self.connected = false;
            self.activity = None;
            self.pending_reminders = None;
            self.control = None;
            self.pending_capture = None;
            self.pending_send = None;
            self.pending_configure = None;
            self.full_confirmation = None;
            self.browser_tasks = browser_ui::BrowserTasks::default();
        }
        self.window = window;
        if window.is_some() {
            match Worker::start(
                self.directory.clone(),
                self.daemon.clone(),
                app.runtime().module_dispatcher(),
            ) {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => eprintln!("octoii-desktop: display connection unavailable: {error}"),
            }
        }
        Ok(())
    }

    pub(super) fn tick(
        &mut self,
        app: &mut App,
        window: Option<WindowId>,
        frames: &ShellFrames<'_>,
        inspect_actions: bool,
        foreground: bool,
    ) -> Result<Option<Duration>, AppError> {
        self.bind_window(app, window)?;
        self.foreground = foreground;
        let Some(window) = window else {
            return Ok(None);
        };
        if let Some(settings) = &self.settings {
            settings.update_appearance(app, window, &self.display, &mut self.appearance)?;
        }
        let mut activity_wake = false;
        while let Some(event) = self
            .worker
            .as_mut()
            .and_then(|worker| worker.events.try_recv().ok())
        {
            activity_wake |= matches!(event, NativeEvent::TerminalActivity { .. });
            self.event(app, window, event)?;
        }
        if self.activity.is_some()
            && self
                .settings
                .as_ref()
                .is_some_and(|settings| !settings.terminal_activity_enabled())
        {
            self.clear_activity(app, window)?;
        }
        self.clear_expired_activity(app, window)?;
        self.finish_full_confirmation(app, window)?;
        self.finish_attachment_pick(app, window)?;
        self.poll_browser_tasks(app, window)?;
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
            let live = octoii_ui::chrome::selected_entries(&self.display, app, window)?;
            worker.live_selection.send_if_modified(|current| {
                if current.as_ref().map(|(instance, _)| instance)
                    == live.as_ref().map(|(instance, _)| instance)
                {
                    return false;
                }
                *current = live;
                true
            });
            let pane = octoii_ui::chrome::active_terminal_pane(&self.display, app, window)?;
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
            let mut sessions = octoii_ui::chrome::agent_sessions(&self.display, app, window)?;
            sessions.extend(octoii_ui::chrome::selected_session(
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
        } else if activity_wake {
            self.intent_actions(app, window)?;
        }
        let reminder_wake = self.deliver_schedule_reminders(app, window)?;
        if let Some(pending) = self.pending_capture.take() {
            if pending.reply.is_closed() {
                return Ok(reminder_wake);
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
                            "octoii-desktop: capture: no committed pane frame became available"
                        );
                    }
                    let _ = pending.reply.send(Err(WindowError::CaptureUnavailable));
                }
                Err(error) => {
                    let _ = pending.reply.send(Err(error));
                }
            }
        }
        Ok(reminder_wake
            .into_iter()
            .chain(self.pending_capture.is_some().then_some(PRESENT_POLL))
            .chain(self.browser_tasks.needs_poll().then_some(PRESENT_POLL))
            .min())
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

    fn user_actions(&mut self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        if let Some(draft) = octoii_ui::chrome::take_submission(&self.display, app, window)?
            && !self.enqueue(UserAction::SendDraft(draft))
        {
            octoii_ui::chrome::complete_submission(
                &self.display,
                app,
                window,
                Err(WindowError::WindowUnavailable.to_string()),
            )?;
        }
        self.intent_actions(app, window)?;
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

    fn pick_attachments(
        &mut self,
        app: &mut App,
        window: WindowId,
        instance: ProcInstance,
    ) -> Result<(), AppError> {
        let result = Rc::new(RefCell::new(None));
        if !self.connected
            || self.attachment_pick.is_some()
            || security_active(&self.display, app, window)?
        {
            return chrome::complete_attachment_pick(
                &self.display,
                app,
                window,
                instance,
                Err("An attachment picker is already active or unavailable.".into()),
            );
        }
        self.attachment_pick = Some(AttachmentPick {
            window,
            instance,
            result: result.clone(),
        });
        app.update_window(window, |w| {
            w.call_module(
                PickFiles {
                    title: Some("Choose files to attach".into()),
                    multiple: true,
                    ..PickFiles::default()
                },
                move |w, selected| match selected {
                    Ok(files) => {
                        w.spawn("Read selected attachment files", move |task| async move {
                            let read = task.background(move || read_attachments(files)).await;
                            let _ = task.write(|_| {
                                result.replace(Some(read));
                            });
                        });
                    }
                    Err(octara::module::ModuleError::Cancelled) => {
                        result.replace(Some(Ok(Vec::new())));
                    }
                    Err(_) => {
                        result.replace(Some(Err("The attachment picker could not open.".into())));
                    }
                },
            );
        })
    }

    fn finish_attachment_pick(&mut self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        if let Some(pick) = self.attachment_pick.take()
            && pick.window == window
        {
            let result = pick.result.borrow_mut().take();
            if let Some(result) = result {
                let result = if security_active(&self.display, app, window)? {
                    Err("File selection closed for a protected review.".into())
                } else {
                    result
                };
                chrome::complete_attachment_pick(
                    &self.display,
                    app,
                    window,
                    pick.instance,
                    result,
                )?;
            } else {
                self.attachment_pick = Some(pick);
            }
        }
        Ok(())
    }

    fn intent_actions(&mut self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        while let Some(intent) = chrome::take_intent(&self.display, app, window)? {
            let action = match intent {
                Intent::AddWorkspace => {
                    if let Some(settings) = &self.settings
                        && !security_active(&self.display, app, window)?
                    {
                        settings.add_workspace(app, window, self.display.clone())?;
                    }
                    continue;
                }
                Intent::SetToolbarLayout { layout } => {
                    if let Some(settings) = &self.settings
                        && let Err(error) = settings.set_toolbar_layout(layout)
                    {
                        chrome::show_notice(&self.display, app, window, Some(error.to_string()))?;
                    }
                    continue;
                }
                Intent::SetSidebarWidth { width } => {
                    if let Some(settings) = &self.settings
                        && let Err(error) = settings.set_sidebar_width(width)
                    {
                        chrome::show_notice(&self.display, app, window, Some(error.to_string()))?;
                    }
                    continue;
                }
                Intent::OpenSettings { page } => {
                    if let Some(settings) = &self.settings
                        && !security_active(&self.display, app, window)?
                    {
                        settings.open(app, window, page)?;
                    }
                    continue;
                }
                Intent::Tool(call) => {
                    let id = call.id;
                    if !self.connected || !self.enqueue(UserAction::Tool { window, call }) {
                        chrome::complete_tool(
                            &self.display,
                            app,
                            window,
                            id,
                            Err(WindowError::WindowUnavailable.to_string()),
                        )?;
                    }
                    continue;
                }
                Intent::Browser {
                    pane,
                    handle,
                    revision,
                    action,
                } => {
                    self.browser_action(app, window, pane, handle, revision, action)?;
                    continue;
                }
                Intent::OpenBrowserEvidence { block } => {
                    if security_active(&self.display, app, window)? {
                        continue;
                    }
                    UserAction::Browser(BrowserRequest::Handoff { block })
                }
                Intent::Open {
                    session,
                    target,
                    place,
                } => UserAction::Open {
                    session,
                    target,
                    place,
                },
                Intent::NewSession {
                    workspace,
                    cwd,
                    prefs,
                } => UserAction::NewSession {
                    workspace,
                    cwd,
                    prefs,
                },
                Intent::Follow { enabled } => {
                    // A subscription reflects the latest local setting even
                    // while the action queue is busy or the daemon reconnects.
                    if let Some(worker) = &self.worker {
                        worker.follow.send_replace(enabled);
                    }
                    continue;
                }
                Intent::PickAttachments { instance } => {
                    self.pick_attachments(app, window, instance)?;
                    continue;
                }
                Intent::CancelTurn { instance, dispatch } => {
                    if !security_active(&self.display, app, window)?
                        && !self.enqueue(UserAction::CancelTurn { instance, dispatch })
                    {
                        chrome::show_notice(
                            &self.display,
                            app,
                            window,
                            Some("Could not request turn cancellation.".into()),
                        )?;
                    }
                    continue;
                }
                Intent::Send {
                    instance,
                    text,
                    attachments,
                } => {
                    if self.pending_send == Some((window, instance)) {
                        continue;
                    }
                    if self.pending_send.is_some() {
                        chrome::complete_send(
                            &self.display,
                            app,
                            window,
                            instance,
                            Err("A composer message is already being sent.".into()),
                        )?;
                    } else if self.enqueue(UserAction::Send {
                        instance,
                        text,
                        attachments,
                    }) {
                        self.pending_send = Some((window, instance));
                        chrome::show_notice(&self.display, app, window, None)?;
                    } else {
                        chrome::complete_send(
                            &self.display,
                            app,
                            window,
                            instance,
                            Err(WindowError::WindowUnavailable.to_string()),
                        )?;
                    }
                    continue;
                }
                Intent::Configure { instance, mode } => UserAction::Configure {
                    window,
                    instance,
                    mode,
                },
                Intent::InspectModel { instance } => {
                    self.request_model(app, window, instance, None)?;
                    continue;
                }
                Intent::SelectModel {
                    instance,
                    selection,
                } => {
                    self.request_model(app, window, instance, Some(selection))?;
                    continue;
                }
                Intent::Notify { instance, .. } => {
                    self.notify_process(app, window, instance)?;
                    continue;
                }
            };
            let confirmation = match &action {
                UserAction::Configure {
                    instance,
                    mode: RunMode::Full,
                    ..
                } => Some(format!(
                    "Enable Full Run Mode for process {}",
                    instance.proc_id
                )),
                UserAction::NewSession { prefs, .. }
                    if prefs.pane_kind == NewPaneKind::Agent && prefs.mode == RunMode::Full =>
                {
                    Some("Start a new Builtin agent in Full Run Mode".into())
                }
                _ => None,
            };
            if matches!(action, UserAction::Configure { .. }) && self.pending_configure.is_some() {
                self.action_rejected(
                    app,
                    window,
                    &action,
                    "A Run Mode change is already in progress.".into(),
                )?;
            } else if !self.connected {
                self.action_rejected(
                    app,
                    window,
                    &action,
                    WindowError::WindowUnavailable.to_string(),
                )?;
            } else if let Some(reason) = confirmation {
                self.confirm_full(app, window, action, reason)?;
            } else {
                self.submit_intent_action(app, window, action)?;
            }
        }
        Ok(())
    }

    fn notify_process(
        &mut self,
        app: &mut App,
        window: WindowId,
        instance: ProcInstance,
    ) -> Result<(), AppError> {
        if self.clear_expired_activity(app, window)? {
            return Ok(());
        }
        let now = app.runtime().now();
        if now < self.next_notification || security_active(&self.display, app, window)? {
            return Ok(());
        }
        let mut notification = LocalNotification::new(
            format!("proc-{}-{}", instance.proc_id, instance.instance_gen),
            "Octoii",
        );
        notification.body = Some("Process activity changed.".into());
        notification.sound = NotificationSound::Silent;
        app.update_window(window, |w| {
            w.notify_module(ScheduleNotification(notification))
        })?;
        self.next_notification = now + NOTIFICATION_INTERVAL;
        Ok(())
    }

    fn deliver_schedule_reminders(
        &mut self,
        app: &mut App,
        window: WindowId,
    ) -> Result<Option<Duration>, AppError> {
        let Some(batch) = self.pending_reminders else {
            return Ok(None);
        };
        if !self.connected
            || self.window != Some(window)
            || security_active(&self.display, app, window)?
        {
            self.pending_reminders = None;
            return Ok(None);
        }
        let now = app.runtime().now();
        if now < self.next_reminder {
            return Ok(Some(self.next_reminder - now));
        }
        self.pending_reminders = None;
        app.update_window(window, |w| {
            w.notify_module(ScheduleNotification(batch.notification()))
        })?;
        self.next_reminder = now + NOTIFICATION_INTERVAL;
        Ok(None)
    }

    fn confirm_full(
        &mut self,
        app: &mut App,
        window: WindowId,
        action: UserAction,
        reason: String,
    ) -> Result<(), AppError> {
        if self.full_confirmation.is_some() || security_active(&self.display, app, window)? {
            return self.action_rejected(
                app,
                window,
                &action,
                "A Full Run Mode confirmation is already open.".into(),
            );
        }
        let (complete, result) = oneshot::channel();
        let complete = RefCell::new(Some(complete));
        let require_biometrics = self
            .settings
            .as_ref()
            .map_or(self.require_biometrics, |settings| {
                settings.require_biometrics(self.require_biometrics)
            });
        let surface = HostSecuritySurface::confirmation(reason.clone(), move |w| {
            let Some(complete) = complete.borrow_mut().take() else {
                return;
            };
            if require_biometrics {
                w.call_module(
                    Authenticate::Native {
                        reason: Redacted::new(reason.clone()),
                    },
                    move |_, result| {
                        let _ = complete.send(matches!(result, Ok(Authentication::NativeVerified)));
                    },
                );
            } else {
                let _ = complete.send(true);
            }
        });
        mount_security_surface(&self.display, app, window, Some(surface.clone()))?;
        self.full_confirmation = Some(FullConfirmation {
            window,
            action,
            surface,
            result,
        });
        Ok(())
    }

    fn finish_full_confirmation(
        &mut self,
        app: &mut App,
        window: WindowId,
    ) -> Result<(), AppError> {
        let Some(mut pending) = self
            .full_confirmation
            .take()
            .filter(|pending| pending.window == window)
        else {
            return Ok(());
        };
        if !security_surface_matches(&self.display, app, window, &pending.surface)? {
            return self.action_rejected(
                app,
                window,
                &pending.action,
                "Full Run Mode confirmation was closed.".into(),
            );
        }
        match pending.result.try_recv() {
            Ok(true) => {
                mount_security_surface(&self.display, app, window, None)?;
                self.submit_intent_action(app, window, pending.action)
            }
            Err(oneshot::error::TryRecvError::Empty) => {
                self.full_confirmation = Some(pending);
                Ok(())
            }
            _ => {
                mount_security_surface(&self.display, app, window, None)?;
                let message = if self.require_biometrics {
                    "Touch ID verification failed or was canceled."
                } else {
                    "Full Run Mode confirmation was canceled."
                };
                self.action_rejected(app, window, &pending.action, message.into())
            }
        }
    }

    fn submit_intent_action(
        &mut self,
        app: &mut App,
        window: WindowId,
        action: UserAction,
    ) -> Result<(), AppError> {
        let configure = match &action {
            UserAction::Configure { instance, mode, .. } => Some((*instance, *mode)),
            _ => None,
        };
        if configure.is_some() && self.pending_configure.is_some() {
            return self.action_rejected(
                app,
                window,
                &action,
                "A Run Mode change is already in progress.".into(),
            );
        }
        if self.enqueue(action) {
            if let Some((instance, mode)) = configure {
                self.pending_configure = Some((window, instance, mode));
            }
            return chrome::show_notice(&self.display, app, window, None);
        }
        let error = WindowError::WindowUnavailable.to_string();
        if let Some((instance, mode)) = configure {
            return chrome::complete_configure(
                &self.display,
                app,
                window,
                instance,
                mode,
                Err(error),
            );
        }
        chrome::show_notice(&self.display, app, window, Some(error))
    }

    fn action_rejected(
        &self,
        app: &mut App,
        window: WindowId,
        action: &UserAction,
        error: String,
    ) -> Result<(), AppError> {
        match action {
            UserAction::Configure { instance, mode, .. } => {
                chrome::complete_configure(&self.display, app, window, *instance, *mode, Err(error))
            }
            _ => chrome::show_notice(&self.display, app, window, Some(error)),
        }
    }

    fn enqueue(&self, action: UserAction) -> bool {
        self.connected
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.actions.try_send(action).is_ok())
    }

    fn request_model(
        &self,
        app: &mut App,
        window: WindowId,
        instance: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> Result<(), AppError> {
        let remember = selection.is_some();
        if !self.enqueue(UserAction::Model {
            window,
            instance,
            selection,
        }) {
            chrome::complete_model(
                &self.display,
                app,
                window,
                instance,
                Err(WindowError::WindowUnavailable.to_string()),
                remember,
            )?;
        }
        Ok(())
    }

    fn finish_send(&mut self, app: &mut App, result: Result<(), String>) -> Result<(), AppError> {
        if let Some((window, instance)) = self.pending_send.take()
            && app.runtime().window(window).is_some()
        {
            chrome::complete_send(&self.display, app, window, instance, result)?;
        }
        Ok(())
    }

    fn event(
        &mut self,
        app: &mut App,
        window: WindowId,
        event: NativeEvent,
    ) -> Result<(), AppError> {
        match event {
            NativeEvent::Online => self.connected = true,
            NativeEvent::SettingsCredential(credential) => {
                if let Some(settings) = &self.settings {
                    settings.set_credential(Some(credential));
                }
            }
            NativeEvent::Offline => {
                if let Some(settings) = &self.settings {
                    settings.set_credential(None);
                }
                self.clear_browsers(app, window)?;
                self.connected = false;
                self.pending_reminders = None;
                chrome::disconnect_tools(&self.display, app, window)?;
                self.clear_activity(app, window)?;
                if let Some(pending) = self.full_confirmation.take()
                    && app.runtime().window(pending.window).is_some()
                {
                    if security_surface_matches(
                        &self.display,
                        app,
                        pending.window,
                        &pending.surface,
                    )? {
                        mount_security_surface(&self.display, app, pending.window, None)?;
                    }
                    self.action_rejected(
                        app,
                        pending.window,
                        &pending.action,
                        WindowError::WindowUnavailable.to_string(),
                    )?;
                }
                if let Some((window, instance, mode)) = self.pending_configure.take()
                    && app.runtime().window(window).is_some()
                {
                    chrome::complete_configure(
                        &self.display,
                        app,
                        window,
                        instance,
                        mode,
                        Err(
                            "The connection closed before the Run Mode change could be confirmed."
                                .into(),
                        ),
                    )?;
                }
                if let Some(control) = self.control.take() {
                    self.terminal.control_state(
                        app,
                        window,
                        control.mount,
                        ControlState::Failed(WindowError::WindowUnavailable.to_string()),
                    )?;
                }
                self.pending_capture = None;
                self.finish_send(
                    app,
                    Err("The connection closed before delivery could be confirmed.".into()),
                )?;
                octoii_ui::chrome::complete_submission(
                    &self.display,
                    app,
                    window,
                    Err(WindowError::WindowUnavailable.to_string()),
                )?;
            }
            NativeEvent::TerminalActivity { lease, frame } => {
                if self
                    .settings
                    .as_ref()
                    .is_some_and(|settings| !settings.terminal_activity_enabled())
                {
                    return Ok(());
                }
                if self.window == Some(window) && self.connected && lease.load(Ordering::Acquire) {
                    if matches!(frame, TerminalActivityFrame::Snapshot(_)) {
                        self.activity = Some(lease.clone());
                    }
                    if self
                        .activity
                        .as_ref()
                        .is_some_and(|active| Arc::ptr_eq(active, &lease))
                    {
                        chrome::apply_terminal_activity(
                            &self.display,
                            app,
                            window,
                            frame,
                            self.foreground,
                        )?;
                    }
                }
            }
            NativeEvent::TerminalActivityEnded(lease) => {
                if self.window == Some(window)
                    && self
                        .activity
                        .as_ref()
                        .is_some_and(|active| Arc::ptr_eq(active, &lease))
                {
                    self.clear_activity(app, window)?;
                }
            }
            NativeEvent::DraftFinished(result) => {
                octoii_ui::chrome::complete_submission(&self.display, app, window, result)?
            }
            NativeEvent::BrowserCited {
                pane,
                handle,
                request_id,
                result,
            } => {
                chrome::complete_browser_cite(
                    &self.display,
                    app,
                    window,
                    &pane,
                    &handle,
                    request_id,
                    result,
                )?;
            }
            NativeEvent::ToolFinished {
                window: target,
                id,
                result,
            } => {
                if self.window == Some(target) && app.runtime().window(target).is_some() {
                    chrome::complete_tool(&self.display, app, target, id, result)?;
                }
            }
            NativeEvent::Schedules {
                rows,
                now_ms,
                reminders,
            } => {
                chrome::publish_schedules(&self.display, app, window, rows, now_ms)?;
                if let Some(batch) = reminders {
                    if self.connected
                        && self.window == Some(window)
                        && !security_active(&self.display, app, window)?
                    {
                        self.pending_reminders = Some(match self.pending_reminders {
                            Some(_) => ReminderBatch::Several,
                            None => batch,
                        });
                    } else {
                        self.pending_reminders = None;
                    }
                }
            }
            NativeEvent::SendFinished { instance, result } => {
                if self
                    .pending_send
                    .is_some_and(|(_, target)| target == instance)
                {
                    self.finish_send(app, result)?;
                }
            }
            NativeEvent::ConfigureFinished {
                window,
                instance,
                mode,
                result,
            } => {
                if self.pending_configure != Some((window, instance, mode)) {
                    return Ok(());
                }
                self.pending_configure = None;
                if app.runtime().window(window).is_some() {
                    chrome::complete_configure(&self.display, app, window, instance, mode, result)?;
                }
            }
            NativeEvent::ModelFinished {
                window,
                instance,
                result,
                remember,
            } => {
                if app.runtime().window(window).is_some() {
                    chrome::complete_model(&self.display, app, window, instance, result, remember)?;
                }
            }
            NativeEvent::Notice(notice) => {
                chrome::show_notice(&self.display, app, window, Some(notice))?;
            }
            NativeEvent::Volumes(snapshot) => {
                octoii_ui::chrome::update(&self.display, app, window, snapshot)?;
                self.intent_actions(app, window)?;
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
                    WindowCommand::Browser { pane, command } => {
                        self.browser_command(app, window, pane, *command, reply)?;
                    }
                    WindowCommand::Capture { panes } => {
                        self.pending_capture = Some(PendingCapture {
                            panes,
                            reply,
                            expires: Instant::now() + WAIT_FOR_PRESENT,
                        });
                    }
                    command => {
                        let result =
                            octoii_ui::chrome::display_command(&self.display, app, window, command)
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

    fn clear_activity(&mut self, app: &mut App, window: WindowId) -> Result<(), AppError> {
        if self.activity.take().is_some() {
            chrome::apply_terminal_activity(
                &self.display,
                app,
                window,
                TerminalActivityFrame::Snapshot(Vec::new()),
                self.foreground,
            )?;
        }
        Ok(())
    }

    fn clear_expired_activity(
        &mut self,
        app: &mut App,
        window: WindowId,
    ) -> Result<bool, AppError> {
        let expired = self
            .activity
            .as_ref()
            .is_some_and(|lease| !lease.load(Ordering::Acquire));
        if expired {
            self.clear_activity(app, window)?;
        }
        Ok(expired)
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
        let (follow, follow_updates) = watch::channel(false);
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
                    DisplayActions {
                        queued: submit,
                        follow: follow_updates,
                    },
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
            follow,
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
    actions: DisplayActions,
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

struct DisplayActions {
    queued: mpsc::Receiver<UserAction>,
    follow: watch::Receiver<bool>,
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
    let mut previous = WindowSnapshot::default();
    let mut baseline = WindowSnapshot::default();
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
                    .window_snapshot(now, &agent_sessions)
                    .await
            }
            .await
            .unwrap_or_else(|_| WindowSnapshot {
                unavailable: true,
                ..WindowSnapshot::default()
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
    mut actions: DisplayActions,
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
            if sender.send(NativeEvent::Online).await.is_err()
                || sender
                    .send(NativeEvent::SettingsCredential(WindowCredential::new(
                        *credential.bytes(),
                    )))
                    .await
                    .is_err()
            {
                return;
            }
            tokio::select! {
                _ = stop.changed() => return,
                _ = serve(channel, sender) => {},
                _ = submit(directory, daemon, &credential, sender, &mut actions.queued) => {},
                _ = sync_follow(directory, &credential, sender, &mut actions.follow) => {},
                _ = observe_schedules(directory, &credential, sender) => {},
                _ = observe_terminal(directory, &credential, sender, &mut terminal.selection) => {},
                _ = observe_terminal_activity(directory, &credential, sender) => {},
                _ = control_terminal(directory, &credential, sender, &mut terminal.controls) => {},
                _ = live_entries::follow(directory, &credential, &mut live.selection, &live.publish) => {},
            }
            live.publish.send_replace(None);
            while actions.queued.try_recv().is_ok() {}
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

async fn observe_schedules(
    directory: &Path,
    credential: &WindowCredential,
    sender: &WakeSender,
) -> Result<(), WindowError> {
    let client = OctoiiClient::window(directory, credential);
    let mut interval = tokio::time::interval(Duration::from_secs(3));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut previous = None;
    let mut edges = ReminderEdges::default();
    loop {
        interval.tick().await;
        let request = Syscall::Schedule {
            request: ScheduleRequest::List { session: None },
        };
        if let Ok(Ok(SyscallReply::Schedule(ScheduleReply::List(rows)))) =
            timeout(REQUEST_TIMEOUT, client.call_syscall(request)).await
        {
            let reminders = edges.observe(&rows);
            let now_ms = wall_now_ms();
            let minute = now_ms / 60_000;
            if reminders.is_some()
                || previous
                    .as_ref()
                    .is_none_or(|(old, time)| old != &rows || *time != minute)
            {
                previous = Some((rows.clone(), minute));
                sender
                    .send(NativeEvent::Schedules {
                        rows,
                        now_ms,
                        reminders,
                    })
                    .await?;
            }
        } else {
            edges = ReminderEdges::default();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReminderBatch {
    One,
    Several,
}

impl ReminderBatch {
    fn notification(self) -> LocalNotification {
        let mut notification = LocalNotification::new(REMINDER_NOTIFICATION_ID, "Octoii");
        notification.body = Some(
            match self {
                Self::One => "A scheduled reminder is due.",
                Self::Several => "Several scheduled reminders are due.",
            }
            .into(),
        );
        notification.sound = NotificationSound::Silent;
        notification
    }
}

#[derive(Default)]
struct ReminderEdges {
    observed: Option<BTreeSet<DispatchId>>,
}

impl ReminderEdges {
    fn observe(&mut self, rows: &[ScheduleView]) -> Option<ReminderBatch> {
        let mut done = BTreeSet::new();
        let mut batch = None;
        for row in rows {
            let notify = matches!(row.schedule.target, ScheduleTarget::Notify { .. });
            for run in row
                .recent
                .iter()
                .filter(|run| run.status == ScheduleRunStatus::Done)
            {
                if !done.insert(run.id) {
                    continue;
                }
                if done.len() > MAX_REMINDER_RUNS {
                    // An incomplete baseline would cause replay on the next poll.
                    self.observed = None;
                    return None;
                }
                if notify
                    && self
                        .observed
                        .as_ref()
                        .is_some_and(|observed| !observed.contains(&run.id))
                {
                    batch = Some(match batch {
                        None => ReminderBatch::One,
                        Some(_) => ReminderBatch::Several,
                    });
                }
            }
        }
        self.observed = Some(done);
        batch
    }
}

fn wall_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

struct ActivityLease(Arc<AtomicBool>);

impl Drop for ActivityLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

async fn observe_terminal_activity(
    directory: &Path,
    credential: &WindowCredential,
    sender: &WakeSender,
) -> Result<(), WindowError> {
    let client = OctoiiClient::window(directory, credential);
    loop {
        if let Ok(Ok(mut feed)) = timeout(REQUEST_TIMEOUT, client.observe_terminal_activity()).await
            && let Ok(Ok(Some(snapshot @ TerminalActivityFrame::Snapshot(_)))) =
                timeout(REQUEST_TIMEOUT, feed.next_frame()).await
        {
            let lease = ActivityLease(Arc::new(AtomicBool::new(true)));
            sender
                .send(NativeEvent::TerminalActivity {
                    lease: lease.0.clone(),
                    frame: snapshot,
                })
                .await?;
            while let Ok(Some(frame)) = feed.next_frame().await {
                sender
                    .send(NativeEvent::TerminalActivity {
                        lease: lease.0.clone(),
                        frame,
                    })
                    .await?;
            }
            let ended = lease.0.clone();
            drop(lease);
            sender
                .send(NativeEvent::TerminalActivityEnded(ended))
                .await?;
        }
        // Activity feed failures do not reconnect the window or detach a viewer.
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

async fn sync_follow(
    directory: &Path,
    credential: &WindowCredential,
    sender: &WakeSender,
    follow: &mut watch::Receiver<bool>,
) -> Result<(), WindowError> {
    let client = OctoiiClient::window(directory, credential);
    while follow.changed().await.is_ok() {
        let enabled = *follow.borrow_and_update();
        if let Err(error) = client
            .window_action(WindowAction::FocusFollow { enabled })
            .await
        {
            sender
                .send(NativeEvent::Notice(format!(
                    "Could not update Follow: {error}"
                )))
                .await?;
        }
    }
    Ok(())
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
        .args(["__window-ticket", "--existing"])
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
    daemon: &Path,
    credential: &WindowCredential,
    sender: &WakeSender,
    actions: &mut mpsc::Receiver<UserAction>,
) -> Result<(), WindowError> {
    let client = OctoiiClient::window(directory, credential);
    while let Some(action) = actions.recv().await {
        let result = match action {
            UserAction::Browser(request) => client
                .call_syscall(Syscall::Browser { request })
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
            UserAction::BrowserCite {
                pane,
                handle,
                target,
                request_id,
                citation,
            } => {
                let result = client
                    .cite_browser(pane.clone(), target, citation)
                    .await
                    .map_err(|error| error.to_string());
                sender
                    .send(NativeEvent::BrowserCited {
                        pane,
                        handle,
                        request_id,
                        result,
                    })
                    .await?;
                continue;
            }
            UserAction::Tool { window, call } => {
                let id = call.id;
                let result = match timeout(
                    REQUEST_TIMEOUT,
                    client.call_syscall(call.into_syscall(wall_now_ms())),
                )
                .await
                {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(_) => Err("The daemon did not reply.".into()),
                };
                sender
                    .send(NativeEvent::ToolFinished { window, id, result })
                    .await?;
                continue;
            }
            UserAction::EarlierTerminal {
                revision,
                pane,
                before,
            } => {
                if let Ok(history) = client.terminal_history(pane.clone(), before, 64).await {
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
                let result = client
                    .send_draft((*draft).clone())
                    .await
                    .map_err(|error| error.to_string());
                sender.send(NativeEvent::DraftFinished(result)).await?;
                continue;
            }
            UserAction::CancelTurn { instance, dispatch } => client
                .window_cancel_turn(instance, dispatch)
                .await
                .map_err(|error| error.to_string()),
            UserAction::Send {
                instance,
                text,
                attachments,
            } => {
                let result = match client
                    .window_send_with_attachments(instance, text, attachments)
                    .await
                {
                    Ok(SendReceipt::Queued) => Ok(()),
                    Ok(_) | Err(RpcClientError::Timeout) => {
                        Err("The daemon did not confirm delivery.".into())
                    }
                    Err(error) => Err(error.to_string()),
                };
                sender
                    .send(NativeEvent::SendFinished { instance, result })
                    .await?;
                continue;
            }
            UserAction::Configure {
                window,
                instance,
                mode,
            } => {
                let (work_mode, access_mode) = mode.modes();
                let result = client
                    .window_configure(instance, work_mode, access_mode)
                    .await
                    .map_err(|error| error.to_string());
                sender
                    .send(NativeEvent::ConfigureFinished {
                        window,
                        instance,
                        mode,
                        result,
                    })
                    .await?;
                continue;
            }
            UserAction::Model {
                window,
                instance,
                selection,
            } => {
                let remember = selection.is_some();
                let result = client
                    .window_model(instance, selection)
                    .await
                    .map_err(|error| error.to_string());
                sender
                    .send(NativeEvent::ModelFinished {
                        window,
                        instance,
                        result,
                        remember,
                    })
                    .await?;
                continue;
            }
            UserAction::Open {
                session,
                target,
                place,
            } => client
                .open_block(session, target, place)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
            UserAction::NewSession {
                workspace,
                cwd,
                prefs,
            } => new_session(directory, daemon, &client, workspace, cwd.as_deref(), prefs).await,
        };
        if let Err(error) = result {
            sender.send(NativeEvent::Notice(error)).await?;
        }
    }
    Ok(())
}

async fn new_session(
    directory: &Path,
    daemon: &Path,
    client: &OctoiiClient,
    workspace: WorkspaceId,
    cwd: Option<&str>,
    prefs: WorkspacePrefs,
) -> Result<(), String> {
    let access = match prefs.mode {
        RunMode::Plan => None,
        RunMode::Ask => Some("ask"),
        RunMode::Auto => Some("auto"),
        RunMode::Full => Some("full"),
    };
    // The cwd is a display hint. The daemon opens the registered workspace
    // checkout and verifies its directory identity before spawning.
    let title = cwd
        .and_then(|cwd| Path::new(cwd).file_name())
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Untitled session");
    let session: SessionId = cli_id(
        directory,
        daemon,
        &[
            "session",
            "create",
            "--workspace",
            &workspace.to_string(),
            &format!("--title={title}"),
        ],
    )
    .await
    .map_err(|error| format!("Could not create a session: {error}"))?;

    let session_arg = session.to_string();
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|path| Path::new(path).is_absolute())
        .unwrap_or_else(|| "/bin/zsh".into());
    let mut spawn = vec!["proc", "spawn", "--json", "--session", &session_arg];
    match prefs.pane_kind {
        NewPaneKind::Agent => {
            spawn.extend(["--kind", "agent", "--builtin"]);
            match access {
                Some(access) => spawn.extend(["--access", access]),
                None => spawn.push("--plan"),
            }
        }
        NewPaneKind::Terminal => spawn.extend(["--", &shell]),
    }
    let bytes = cli_output(directory, daemon, &spawn)
        .await
        .map_err(|error| {
            format!("Created session {session}, but could not start its process: {error}")
        })?;
    let record: ProcRecord = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Invalid process record: {error}"))?;
    if record.session_id != session {
        return Err("The new process did not match its Session.".into());
    }
    let model = if prefs.pane_kind == NewPaneKind::Agent {
        prefs.model_id.map(|reference| ModelSelection {
            reference,
            effort: prefs.effort,
        })
    } else {
        None
    };
    let restored = if let Some(model) = model {
        if record.driver != DriverKind::Builtin {
            return Err("The new process did not match the Builtin launch.".into());
        }
        restore_model(client, record.instance(), model).await
    } else {
        Ok(())
    };
    let proc = ProcRef::local(record.id.to_string());
    let target = match prefs.pane_kind {
        NewPaneKind::Agent => BlockTarget::Agent(proc),
        NewPaneKind::Terminal => BlockTarget::Terminal(proc),
    };
    client
        .open_block(session, target, BlockPlacement::Replace)
        .await
        .map(|_| ())
        .map_err(|error| {
            format!("Created session {session}, but could not open its pane: {error}")
        })?;
    restored.map_err(|error| format!("Created session {session} with the profile model. Could not apply the workspace model: {error}"))
}

async fn restore_model(
    client: &OctoiiClient,
    instance: ProcInstance,
    selection: ModelSelection,
) -> Result<(), String> {
    let configured = timeout(REQUEST_TIMEOUT, async {
        while client.window_model(instance, None).await?.is_none() {
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
        client.window_model(instance, Some(selection.clone())).await
    })
    .await
    .map_err(|_| "The new Builtin did not become ready before the timeout.".to_owned())?
    .map_err(|error| error.to_string())?;
    if configured.is_some_and(|info| info.selected == selection) {
        Ok(())
    } else {
        Err("The daemon did not confirm the workspace model.".into())
    }
}

async fn cli_id<T: std::str::FromStr>(
    directory: &Path,
    daemon: &Path,
    args: &[&str],
) -> Result<T, String> {
    let bytes = cli_output(directory, daemon, args).await?;
    std::str::from_utf8(&bytes)
        .ok()
        .and_then(|id| id.trim().parse().ok())
        .ok_or_else(|| "Octoii returned an invalid ID.".into())
}

async fn cli_output(directory: &Path, daemon: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    // The profile's CLI holds the Login Keychain integration for host RPC.
    let output = timeout(
        REQUEST_TIMEOUT,
        Command::new(daemon)
            .arg("--data-dir")
            .arg(directory)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "The daemon request timed out and may have completed.".to_owned())?
    .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(if detail.trim().is_empty() {
            output.status.to_string()
        } else {
            detail.trim().to_owned()
        });
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_inspect::HeadlessDriver;
    use octara_modules::notifications::{self, CancelNotification, PermissionStatus};
    use octoii_core::{
        HostId, ProcId, ProcState, SessionRecord, TerminalActivity, TerminalMetadata,
        TerminalNotice, TerminalProgramState, TerminalProgramStatus,
    };

    fn instance(id: u8) -> ProcInstance {
        ProcInstance {
            proc_id: ProcId([id; 16]),
            instance_gen: 1,
        }
    }

    #[test]
    fn native_browser_handoff_routes_the_verified_artifact_identity() {
        use octara::model::semantic::SemanticAction;
        use octara_inspect::{AgentAction, AgentCommand, AgentRequest};
        use octoii_client::rpc::MountedBlock;
        use octoii_core::{
            ArtifactLink, ArtifactPointer, BlockKind, BlockRef, BrowserEvidence,
            browser::BrowserTarget,
        };

        let (display, mut driver) = (WindowMount::default(), HeadlessDriver::default());
        let window = driver.launch(octoii_ui::app(display.clone())).unwrap()[0];
        let mut host = DesktopHost::new(
            PathBuf::new(),
            PathBuf::new(),
            display.clone(),
            TerminalMount::default(),
            BrowserMount::default(),
            false,
        );
        let (actions, mut queued) = mpsc::channel(1);
        host.worker = Some(Worker {
            events: mpsc::channel(1).1,
            terminal_updates: watch::channel(None).1,
            actions,
            follow: watch::channel(false).0,
            agent_sessions: watch::channel(Default::default()).0,
            live_selection: watch::channel(Default::default()).0,
            terminal: watch::channel(Default::default()).0,
            controls: mpsc::channel(1).0,
            stop: watch::channel(()).0,
        });
        host.connected = true;
        let session = SessionId([30; 16]);
        chrome::update(
            &display,
            driver.app_mut(),
            window,
            WindowSnapshot {
                sessions: vec![SessionRecord {
                    id: session,
                    workspace: WorkspaceId([31; 16]),
                    title: "Handoff".into(),
                    created_ms: 0,
                }],
                ..WindowSnapshot::default()
            },
        )
        .unwrap();
        let kind = BlockKind::Artifact("host-screenshot".into());
        let block = BlockRef::for_kind(session, &kind);
        let mounted = MountedBlock {
            pane: PaneRef {
                block,
                kind,
                owner: instance(36),
                recorded: None,
                source_cursor: serde_json::from_value(serde_json::json!({
                    "volume": vec![0; 16], "epoch": 1, "seq": 1,
                    "key_epoch": 0, "head_hash": vec![0; 32],
                }))
                .unwrap(),
            },
            title: "Host screenshot".into(),
            text: None,
            browser: None,
            browser_evidence: Some(Box::new(BrowserEvidence {
                artifact: ArtifactLink {
                    block,
                    title: "Host screenshot".into(),
                    content: ArtifactPointer {
                        origin: HostId([34; 32]),
                        digest: [35; 32],
                        size: 1800,
                    },
                },
                target: BrowserTarget::HostPort {
                    host: HostId([34; 32]),
                    port: 8080,
                    path: "/app".into(),
                },
            })),
        };
        chrome::display_command(
            &display,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block: mounted,
                place: BlockPlacement::Replace,
                scope: Some(session),
                focus: false,
            },
        )
        .unwrap();
        let activate = |driver: &mut HeadlessDriver| {
            let tree = driver.app().runtime().window(window).unwrap().tree();
            let [button] = tree.test_ids("browser-evidence-open") else {
                panic!("missing Browser Artifact CTA")
            };
            let target = tree.guard(*button);
            assert!(
                driver
                    .execute(AgentRequest::new(
                        Some(window),
                        AgentCommand::Act {
                            target,
                            action: AgentAction::Semantic {
                                action: SemanticAction::Activate
                            },
                        }
                    ))
                    .ok
            );
        };
        activate(&mut driver);
        host.intent_actions(driver.app_mut(), window).unwrap();
        assert!(
            matches!(queued.try_recv().unwrap(), UserAction::Browser(BrowserRequest::Handoff { block: selected }) if selected == block)
        );
        assert!(queued.try_recv().is_err());

        activate(&mut driver);
        let protected = HostSecuritySurface::new(|_| octara::prelude::text("Review policy change"));
        mount_security_surface(&display, driver.app_mut(), window, Some(protected)).unwrap();
        host.intent_actions(driver.app_mut(), window).unwrap();
        assert!(queued.try_recv().is_err());
    }

    fn notification_id(target: ProcInstance) -> String {
        format!("proc-{}-{}", target.proc_id, target.instance_gen)
    }

    #[test]
    fn schedule_reminder_edges_require_a_new_done_notify_dispatch() {
        use octoii_core::schedule::{Schedule, ScheduleId, ScheduleRun, ScheduleSource, Trigger};

        let row = |id, target, runs| ScheduleView {
            schedule: Schedule {
                id: ScheduleId([id; 16]),
                session: SessionId([1; 16]),
                title: "Fixture".into(),
                host: HostId([1; 32]),
                trigger: Trigger::Once { at_ms: 1 },
                target,
                policy: Default::default(),
                source: ScheduleSource::User,
                enabled: true,
            },
            next_at_ms: None,
            runs: 0,
            recent: runs,
        };
        let run = |id, status| ScheduleRun {
            id: DispatchId([id; 16]),
            scheduled_ms: 1,
            observed_ms: 2,
            status,
        };
        let mut rows = vec![
            row(
                1,
                ScheduleTarget::Notify {
                    title: "private title".into(),
                    body: "private body".into(),
                },
                vec![
                    run(1, ScheduleRunStatus::Done),
                    run(2, ScheduleRunStatus::Queued),
                ],
            ),
            row(
                2,
                ScheduleTarget::Script {
                    source: "() => {}".into(),
                },
                Vec::new(),
            ),
        ];
        let mut edges = ReminderEdges::default();
        assert_eq!(edges.observe(&rows), None);
        rows[1].recent.push(run(3, ScheduleRunStatus::Done));
        assert_eq!(edges.observe(&rows), None);
        rows[1].schedule.target = rows[0].schedule.target.clone();
        assert_eq!(edges.observe(&rows), None);
        rows[0].recent[1].status = ScheduleRunStatus::Done;
        rows[0].recent.push(run(2, ScheduleRunStatus::Done));
        assert_eq!(edges.observe(&rows), Some(ReminderBatch::One));
        assert_eq!(edges.observe(&rows), None);
        rows[0].recent.extend([
            run(4, ScheduleRunStatus::Done),
            run(5, ScheduleRunStatus::Done),
        ]);
        assert_eq!(edges.observe(&rows), Some(ReminderBatch::Several));
        assert_eq!(ReminderEdges::default().observe(&rows), None);
        assert_eq!(
            ReminderBatch::One.notification().sound,
            NotificationSound::Silent
        );
    }

    #[test]
    fn native_schedule_delivery_coalesces_and_drops_reminders_under_security() {
        let display = WindowMount::default();
        let notifications = notifications::mock();
        notifications.set_permission(PermissionStatus::Granted);
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(octoii_ui::app(display.clone()).with_module(notifications.clone()))
            .unwrap()[0];
        let mut host = DesktopHost::new(
            PathBuf::new(),
            PathBuf::new(),
            display.clone(),
            TerminalMount::default(),
            BrowserMount::default(),
            false,
        );
        host.window = Some(window);
        host.event(driver.app_mut(), window, NativeEvent::Online)
            .unwrap();
        let publish = |host: &mut DesktopHost, driver: &mut HeadlessDriver| {
            host.event(
                driver.app_mut(),
                window,
                NativeEvent::Schedules {
                    rows: Vec::new(),
                    now_ms: 0,
                    reminders: Some(ReminderBatch::One),
                },
            )
            .unwrap();
        };
        let secure = |driver: &mut HeadlessDriver, enabled: bool| {
            let surface =
                enabled.then(|| HostSecuritySurface::new(|_| octara::prelude::text("Approval")));
            mount_security_surface(&display, driver.app_mut(), window, surface).unwrap();
        };

        secure(&mut driver, true);
        publish(&mut host, &mut driver);
        secure(&mut driver, false);
        assert_eq!(
            host.deliver_schedule_reminders(driver.app_mut(), window)
                .unwrap(),
            None
        );
        assert!(!notifications.delivered(REMINDER_NOTIFICATION_ID));

        publish(&mut host, &mut driver);
        publish(&mut host, &mut driver);
        assert_eq!(host.pending_reminders, Some(ReminderBatch::Several));
        host.deliver_schedule_reminders(driver.app_mut(), window)
            .unwrap();
        assert!(notifications.delivered(REMINDER_NOTIFICATION_ID));
        driver
            .app_mut()
            .update_window(window, |w| {
                w.notify_module(CancelNotification {
                    id: REMINDER_NOTIFICATION_ID.into(),
                })
            })
            .unwrap();

        publish(&mut host, &mut driver);
        assert_eq!(
            host.deliver_schedule_reminders(driver.app_mut(), window)
                .unwrap(),
            Some(NOTIFICATION_INTERVAL)
        );
        secure(&mut driver, true);
        driver.advance_to(NOTIFICATION_INTERVAL).unwrap();
        host.deliver_schedule_reminders(driver.app_mut(), window)
            .unwrap();
        secure(&mut driver, false);
        host.deliver_schedule_reminders(driver.app_mut(), window)
            .unwrap();
        assert!(!notifications.delivered(REMINDER_NOTIFICATION_ID));
    }

    #[test]
    fn native_delivery_drops_secured_and_rate_limited_notifications() {
        let display = WindowMount::default();
        let notifications = notifications::mock();
        notifications.set_permission(PermissionStatus::Granted);
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(octoii_ui::app(display.clone()).with_module(notifications.clone()))
            .unwrap()[0];
        let mut host = DesktopHost::new(
            PathBuf::new(),
            PathBuf::new(),
            display.clone(),
            TerminalMount::default(),
            BrowserMount::default(),
            false,
        );
        let surface = HostSecuritySurface::new(|_| octara::prelude::text("Approval"));
        mount_security_surface(&display, driver.app_mut(), window, Some(surface)).unwrap();
        host.notify_process(driver.app_mut(), window, instance(1))
            .unwrap();
        mount_security_surface(&display, driver.app_mut(), window, None).unwrap();
        host.notify_process(driver.app_mut(), window, instance(2))
            .unwrap();
        host.notify_process(driver.app_mut(), window, instance(3))
            .unwrap();
        assert!(!notifications.delivered(&notification_id(instance(1))));
        assert!(notifications.delivered(&notification_id(instance(2))));
        assert!(!notifications.delivered(&notification_id(instance(3))));

        driver.advance_to(NOTIFICATION_INTERVAL).unwrap();
        assert!(!notifications.delivered(&notification_id(instance(1))));
        assert!(!notifications.delivered(&notification_id(instance(3))));
        host.notify_process(driver.app_mut(), window, instance(4))
            .unwrap();
        assert!(notifications.delivered(&notification_id(instance(4))));
    }

    #[test]
    fn native_activity_wakes_without_a_viewer_and_fences_reconnect_replay() {
        let display = WindowMount::default();
        let notifications = notifications::mock();
        notifications.set_permission(PermissionStatus::Granted);
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(octoii_ui::app(display.clone()).with_module(notifications.clone()))
            .unwrap()[0];
        let mut host = DesktopHost::new(
            PathBuf::new(),
            PathBuf::new(),
            display.clone(),
            TerminalMount::default(),
            BrowserMount::default(),
            false,
        );
        let session = SessionId([2; 16]);
        let target = instance(1);
        chrome::update(
            &display,
            driver.app_mut(),
            window,
            WindowSnapshot {
                sessions: vec![SessionRecord {
                    id: session,
                    workspace: WorkspaceId([3; 16]),
                    title: "Test".into(),
                    created_ms: 0,
                }],
                processes: vec![ProcRecord {
                    id: target.proc_id,
                    instance_gen: target.instance_gen,
                    display_ref: "p1".into(),
                    name: None,
                    depth: 0,
                    budget: Default::default(),
                    isolation: Default::default(),
                    session_id: session,
                    kind: Default::default(),
                    spawned_by: None,
                    host: HostId([4; 32]),
                    driver: DriverKind::Pty { agent: None },
                    provider_binding: None,
                    account_source: Default::default(),
                    access_mode: Default::default(),
                    work_mode: Default::default(),
                    state: ProcState::Running,
                    cwd_hint: String::new(),
                    created_ms: 0,
                    exited_ms: None,
                }],
                ..Default::default()
            },
        )
        .unwrap();
        let snapshot = TerminalActivityFrame::Snapshot(vec![TerminalActivity {
            target,
            session,
            boundary: None,
            metadata: TerminalMetadata {
                status: Some(TerminalProgramStatus {
                    state: TerminalProgramState::Blocked,
                    summary: "program text".into(),
                }),
                ..Default::default()
            },
        }]);
        let notice = TerminalActivityFrame::Notification(TerminalNotice {
            target,
            session,
            title: Some("untrusted title".into()),
            body: "untrusted body".into(),
        });
        let send =
            |host: &mut DesktopHost, driver: &mut HeadlessDriver, lease: &ActivityLease, frame| {
                host.event(
                    driver.app_mut(),
                    window,
                    NativeEvent::TerminalActivity {
                        lease: lease.0.clone(),
                        frame,
                    },
                )
                .unwrap();
            };
        host.window = Some(window);
        host.event(driver.app_mut(), window, NativeEvent::Online)
            .unwrap();
        let old = ActivityLease(Arc::new(AtomicBool::new(true)));
        host.event(
            driver.app_mut(),
            WindowId::default(),
            NativeEvent::TerminalActivity {
                lease: old.0.clone(),
                frame: snapshot.clone(),
            },
        )
        .unwrap();
        assert!(host.activity.is_none());
        send(&mut host, &mut driver, &old, snapshot.clone());
        send(&mut host, &mut driver, &old, notice.clone());
        let old_lease = old.0.clone();
        drop(old);
        host.intent_actions(driver.app_mut(), window).unwrap();
        assert!(host.activity.is_none());
        assert!(!notifications.delivered(&notification_id(target)));

        let fresh = ActivityLease(Arc::new(AtomicBool::new(true)));
        send(&mut host, &mut driver, &fresh, snapshot);
        host.event(
            driver.app_mut(),
            window,
            NativeEvent::TerminalActivityEnded(old_lease),
        )
        .unwrap();
        assert!(
            host.activity
                .as_ref()
                .is_some_and(|lease| Arc::ptr_eq(lease, &fresh.0))
        );
        host.intent_actions(driver.app_mut(), window).unwrap();
        assert!(!notifications.delivered(&notification_id(target)));
        send(&mut host, &mut driver, &fresh, notice);
        host.intent_actions(driver.app_mut(), window).unwrap();
        assert!(notifications.delivered(&notification_id(target)));
    }

    #[test]
    fn dismissed_full_confirmation_drops_late_biometric_result() {
        let display = WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(octoii_ui::app(display.clone())).unwrap()[0];
        let mut host = DesktopHost::new(
            PathBuf::new(),
            PathBuf::new(),
            display.clone(),
            TerminalMount::default(),
            BrowserMount::default(),
            false,
        );
        let surface = HostSecuritySurface::new(|_| octara::prelude::text("Touch ID"));
        mount_security_surface(&display, driver.app_mut(), window, Some(surface.clone())).unwrap();
        let (complete, result) = oneshot::channel();
        host.full_confirmation = Some(FullConfirmation {
            window,
            action: UserAction::Configure {
                window,
                instance: ProcInstance {
                    proc_id: ProcId([1; 16]),
                    instance_gen: 1,
                },
                mode: RunMode::Full,
            },
            surface,
            result,
        });
        mount_security_surface(&display, driver.app_mut(), window, None).unwrap();
        host.finish_full_confirmation(driver.app_mut(), window)
            .unwrap();
        assert!(complete.send(true).is_err());
        assert!(host.full_confirmation.is_none());
    }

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
            "block": { "session_id": octoii_core::SessionId([1; 16]), "id": octoii_core::BlockId([2; 16]) },
            "kind": { "terminal": octoii_core::ProcId([3; 16]) },
            "owner": { "proc_id": octoii_core::ProcId([3; 16]), "instance_gen": 1 },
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
