use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use octara::prelude::*;
use octara_modules::picker::PickedFile;
use octoii_client::{
    DeviceId, ModelInfo, RuntimeHandle,
    workspace::{DiffScope, WorkspaceDiff},
};
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent},
    llm::InputContent,
    permissions::Mode,
    view::ViewRef,
};

use crate::{
    PlatformBridge, SettingsRoute, WorkspaceRoute,
    activity::Activity,
    bridge::{Bridge, SharedEvents},
    security::SecurityRequest,
    theme::{ThemeSettings, resolve_theme},
};

/// Logical width of the mounted workbench panel.
#[derive(Clone, Copy)]
pub struct WorkbenchPaneWidth(pub ReadSignal<f32>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PalettePage {
    #[default]
    Main,
    Models,
    Modes,
    Workspaces,
    ThreadInfo,
}

#[derive(Clone, Copy)]
pub enum LaunchAgentAction {
    Install,
    Uninstall,
}

#[derive(Clone)]
pub struct Attachment {
    pub name: String,
    pub content: InputContent,
}

#[derive(Clone)]
pub enum DraftFile {
    Path(PathBuf),
    Picked(Arc<PickedFile>),
}

impl DraftFile {
    pub fn name(&self) -> String {
        match self {
            Self::Path(path) => path.file_name().map_or_else(
                || "Attachment".into(),
                |name| name.to_string_lossy().into_owned(),
            ),
            Self::Picked(file) => file.name.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Preparing,
    Sending(DeviceId),
    Queued(DeviceId),
}

#[derive(Clone)]
pub struct MessagePreview {
    pub id: u64,
    pub parts: Arc<[MessagePart]>,
    pub files: Vec<String>,
}

impl PartialEq for MessagePreview {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && Arc::ptr_eq(&self.parts, &other.parts) && self.files == other.files
    }
}

#[derive(Clone)]
pub struct PendingMessage {
    pub(super) after: Option<u64>,
    pub preview: MessagePreview,
    pub delivery: Delivery,
}

impl PendingMessage {
    pub fn is_queued(&self) -> bool {
        matches!(self.delivery, Delivery::Queued(_))
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct ChromePadding {
    pub left: f32,
    pub right: f32,
    pub bottom: f32,
}

impl ChromePadding {
    fn memo(b: &mut BuildCx<'_>) -> Memo<Self> {
        let chrome = b.window_chrome();
        let viewport = b.viewport();
        b.memo(move |r| {
            let chrome = r.get(chrome);
            let Some(rect) = chrome.traffic_light_rect else {
                return Self {
                    left: chrome.leading_inset,
                    right: chrome.trailing_inset,
                    bottom: chrome.titlebar_height,
                };
            };
            let width = r.get(viewport).size.width;
            // Layout uses physical left/right. Native leading/trailing may follow RTL.
            let inset = chrome.leading_inset.max(chrome.trailing_inset);
            let bottom = rect.bottom();
            if rect.x <= width - rect.right() {
                Self {
                    left: inset.max(rect.right()).max(80.0),
                    bottom,
                    ..Self::default()
                }
            } else {
                Self {
                    right: inset.max(width - rect.x).max(80.0),
                    bottom,
                    ..Self::default()
                }
            }
        })
    }
}

#[derive(Clone, Copy)]
pub struct LayoutState {
    pub current: Signal<Option<String>>,
    pub thread_history: Navigator<Option<String>>,
    pub workspace: Navigator<WorkspaceRoute>,
    pub section: Memo<WorkspaceRoute>,
    pub compact: Memo<bool>,
    pub chrome_padding: Memo<ChromePadding>,
    pub sidebar_open: Binding<bool>,
    pub panel_open: Binding<bool>,
    pub panel_filled: Signal<bool>,
    pub main_zoomed: Signal<bool>,
    pub sidebar_active: Signal<bool>,
    pub peek: Signal<Option<crate::prose::PeekTarget>>,
    pub commands_open: Signal<bool>,
    pub palette_page: Signal<PalettePage>,
    pub lineage_open: Signal<bool>,
    pub settings: Navigator<SettingsRoute>,
    pub settings_open: Memo<bool>,
}

impl LayoutState {
    fn new(b: &mut BuildCx<'_>, compact: Memo<bool>) -> Self {
        let inline_sidebar = b.persisted("octoii.sidebar-open", || true);
        let drawer = b.signal(false);
        let sidebar_open = b.binding(
            move |r| {
                let open = if r.get(compact) {
                    drawer
                } else {
                    inline_sidebar
                };
                r.get(open)
            },
            move |w, value| {
                let open = if w.get(compact) {
                    drawer
                } else {
                    inline_sidebar
                };
                w.set_if_changed(open, value);
            },
        );
        let workspace = WorkspaceRoute::router(b).navigator();
        let section = b.memo(move |r| workspace.current(r));
        let desktop_panel = b.persisted("octoii.panel-open", || false);
        let panel_open = b.binding(
            move |r| match r.get(section) {
                WorkspaceRoute::Workbench => true,
                WorkspaceRoute::Thread => !r.get(compact) && r.get(desktop_panel),
                WorkspaceRoute::Automations => false,
            },
            move |w, open| {
                let route = w.get(section);
                if route == WorkspaceRoute::Workbench {
                    if !open {
                        workspace.pop(w);
                    }
                } else if w.get(compact) && open {
                    if route == WorkspaceRoute::Thread {
                        workspace.push(w, WorkspaceRoute::Workbench);
                    }
                } else {
                    w.set_if_changed(desktop_panel, open);
                }
            },
        );
        b.watch(
            move |r| r.get(compact),
            move |w, compact, previous| {
                if *compact
                    && previous.is_some()
                    && w.get(desktop_panel)
                    && w.get(section) == WorkspaceRoute::Thread
                {
                    w.set(desktop_panel, false);
                    workspace.push(w, WorkspaceRoute::Workbench);
                }
            },
        );
        let settings = SettingsRoute::router(b).navigator();
        let current = b.persisted("octoii.selected-thread", || None);
        let initial_thread = b.sample(current);
        let thread_history = crate::routes::thread_router(b, initial_thread).navigator();
        Self {
            current,
            thread_history,
            workspace,
            section,
            compact,
            chrome_padding: ChromePadding::memo(b),
            sidebar_open,
            panel_open,
            panel_filled: b.persisted("octoii.panel-filled", || false),
            main_zoomed: b.signal(false),
            sidebar_active: b.signal(false),
            peek: b.signal(None),
            commands_open: b.signal(false),
            palette_page: b.signal(PalettePage::Main),
            lineage_open: b.signal(false),
            settings,
            settings_open: b.memo(move |r| settings.current(r).is_open()),
        }
    }
}

#[derive(Clone, Copy)]
pub struct NewThreadDraft {
    pub text: Signal<String>,
    pub model: Signal<String>,
    pub mode: Signal<Mode>,
    pub files: Signal<Vec<DraftFile>>,
    pub sending: Signal<bool>,
}

#[derive(Clone, Copy)]
pub struct ComposerState {
    pub text: Signal<String>,
    pub(super) saved: Signal<BTreeMap<String, String>>,
    pub references: Signal<BTreeMap<String, Vec<ViewRef>>>,
    pub attachments: Signal<BTreeMap<String, Vec<Attachment>>>,
    pub pending: Signal<BTreeMap<String, Vec<PendingMessage>>>,
    pub(super) send_seq: Signal<u64>,
    pub models: Signal<Vec<ModelInfo>>,
    pub model: Signal<String>,
    pub mode: Signal<Mode>,
    pub workspace: Signal<Option<String>>,
    pub saving_effort: Signal<bool>,
    pub primary_modifier: Signal<bool>,
    pub stopping: StateList<String, ()>,
    pub new_thread: NewThreadDraft,
}

impl ComposerState {
    fn new(b: &mut BuildCx<'_>, model: String) -> Self {
        Self {
            text: b.persisted("octoii.composer", String::new),
            saved: b.persisted("octoii.drafts", BTreeMap::new),
            references: b.persisted("octoii.references", BTreeMap::new),
            attachments: b.signal(BTreeMap::new()),
            pending: b.signal(BTreeMap::new()),
            send_seq: b.signal(0),
            models: b.signal(RuntimeHandle::models()),
            model: b.signal(model.clone()),
            mode: b.signal(Mode::Default),
            workspace: b.signal(None),
            new_thread: NewThreadDraft {
                text: b.persisted("octoii.new-draft", String::new),
                model: b.signal(model),
                mode: b.signal(Mode::Default),
                files: b.signal(Vec::new()),
                sending: b.signal(false),
            },
            saving_effort: b.signal(false),
            primary_modifier: b.signal(false),
            stopping: b.list(),
        }
    }

    pub fn preparing(self, r: &mut ReadCx<'_>, thread: &str) -> bool {
        r.with(self.pending, |pending| {
            pending.get(thread).is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.delivery == Delivery::Preparing)
            })
        })
    }
}

#[derive(Clone, Copy)]
pub struct AppearanceState {
    pub theme: Store<ThemeSettings>,
    pub scheme: Memo<ColorScheme>,
    pub active_theme: Memo<Theme>,
    pub reduce_motion: Memo<bool>,
    pub content_zoom: Signal<f32>,
    pub prose_theme: Memo<crate::prose::ProseTheme>,
}

impl AppearanceState {
    fn new(b: &mut BuildCx<'_>, settings: ThemeSettings) -> Self {
        let theme = b.store(settings);
        let preferences = b.system_preferences();
        let scheme = b.memo(move |r| {
            r.get(theme.appearance())
                .scheme(r.get(preferences).color_scheme)
        });
        let reduce_motion = b.memo(move |r| {
            r.get(theme.reduce_motion())
                .enabled(r.get(preferences).reduced_motion)
        });
        let content_zoom = b.persisted("octoii.content-zoom", || 0.0_f32);
        let active_theme = b.memo(Self::compute_active_theme(theme, scheme, reduce_motion));
        Self {
            theme,
            scheme,
            active_theme,
            reduce_motion,
            content_zoom,
            prose_theme: b.memo(crate::prose::compute_theme(theme, scheme, content_zoom)),
        }
    }

    fn compute_active_theme(
        theme: Store<ThemeSettings>,
        scheme: Memo<ColorScheme>,
        reduce_motion: Memo<bool>,
    ) -> impl Fn(&mut ReadCx<'_>) -> Theme {
        move |r| {
            let scheme = r.get(scheme);
            let size = r.get(theme.ui_font_size());
            let reduced = r.get(reduce_motion);
            let interface_style = r.get(theme.interface_style());
            let glass_panes = r.get(theme.glass_panes());
            let density = r.get(theme.density());
            r.with2(theme.ui_font(), theme.code_font(), |ui, code| {
                resolve_theme(
                    scheme,
                    size,
                    ui,
                    code,
                    reduced,
                    interface_style,
                    glass_panes,
                    density,
                )
            })
        }
    }
}

#[derive(Clone, Copy)]
pub struct StatusState {
    pub launch_agent: Signal<Option<bool>>,
    pub launch_at_login: Signal<Option<bool>>,
    pub network_online: Signal<Option<bool>>,
    pub last_sync: Signal<Option<String>>,
    pub error: Signal<Option<String>>,
    pub copied_notice: Signal<bool>,
    pub(super) copied_seq: Signal<u64>,
}

#[derive(Clone, Copy)]
pub struct App {
    runtime: Signal<RuntimeHandle>,
    platform: Signal<Arc<dyn PlatformBridge>>,
    pub data: Bridge,
    pub activity: Activity,
    pub scope: ScopeId,
    pub layout: LayoutState,
    pub composer: ComposerState,
    pub appearance: AppearanceState,
    pub workspace_info: Signal<BTreeMap<String, Arc<WorkspaceDiff>>>,
    pub status: StatusState,
    pub security: Signal<Option<SecurityRequest>>,
}

impl App {
    pub fn notify_copied(&self, w: &mut WriteCx<'_>) {
        let next = w.get(self.status.copied_seq).wrapping_add(1);
        w.set(self.status.copied_seq, next);
        w.set_if_changed(self.status.copied_notice, true);
        let status = self.status;
        w.spawn_in(self.scope, "Clear copied notice", move |task| async move {
            task.sleep(Duration::from_millis(1000)).await;
            task.write(move |w| {
                if w.get(status.copied_seq) == next {
                    w.set_if_changed(status.copied_notice, false);
                }
            });
        });
    }

    pub fn zoom_in(&self, w: &mut WriteCx<'_>) {
        w.update(self.appearance.content_zoom, |zoom| {
            *zoom = (*zoom + 1.0).clamp(-4.0, 8.0);
        });
    }

    pub fn zoom_out(&self, w: &mut WriteCx<'_>) {
        w.update(self.appearance.content_zoom, |zoom| {
            *zoom = (*zoom - 1.0).clamp(-4.0, 8.0);
        });
    }

    pub fn zoom_reset(&self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.appearance.content_zoom, 0.0);
    }

    pub fn toggle_pane_zoom(&self, w: &mut WriteCx<'_>) {
        if w.get(self.layout.panel_open) {
            w.update(self.layout.panel_filled, |filled| *filled = !*filled);
        } else if !w.get(self.layout.compact) {
            w.update(self.layout.main_zoomed, |zoomed| *zoomed = !*zoomed);
        }
    }

    pub fn new(
        b: &mut BuildCx<'_>,
        runtime: RuntimeHandle,
        platform: Arc<dyn PlatformBridge>,
        theme: ThemeSettings,
    ) -> Self {
        let launch_agent = platform.launch_agent_installed().ok().flatten();
        let breakpoint = b.breakpoint();
        let compact = b.memo(move |r| r.get(breakpoint) == Breakpoint::Compact);
        let runtime = runtime.for_window();
        let data = Bridge::bind(b, runtime.clone());
        let model = runtime
            .reactive()
            .snapshot()
            .catalog
            .preferences
            .model()
            .to_owned();
        let app = Self {
            data,
            activity: Activity::new(b),
            scope: b.scope(),
            runtime: b.signal(runtime.clone()),
            platform: b.signal(platform.clone()),
            layout: LayoutState::new(b, compact),
            composer: ComposerState::new(b, model),
            workspace_info: b.signal(BTreeMap::new()),
            appearance: AppearanceState::new(b, theme),
            security: b.signal(None),
            status: StatusState {
                launch_agent: b.signal(launch_agent),
                launch_at_login: b.signal(None),
                network_online: b.signal(None),
                last_sync: b.signal(None),
                error: b.signal(None),
                copied_notice: b.signal(false),
                copied_seq: b.signal(0),
            },
        };
        platform.bind_window(b, app);
        app.activity.bind(b, app);
        if let Some(mut changes) = platform.primary_modifier_changes() {
            b.spawn("Composer modifier", move |task| async move {
                loop {
                    let pressed = *changes.borrow_and_update();
                    if task
                        .write(|w| w.set_if_changed(app.composer.primary_modifier, pressed))
                        .is_none()
                        || changes.changed().await.is_err()
                    {
                        break;
                    }
                }
            });
        }
        b.watch(
            move |r| app.waiting_approval_count(r),
            move |w, &count, previous| {
                w.set_app_badge((count > 0).then(|| Arc::from(count.to_string())));
                if previous == Some(&0) && count > 0 {
                    w.request_user_attention(UserAttention::Informational);
                } else if count == 0 && previous.is_some_and(|previous| *previous > 0) {
                    w.notify_module(HapticToken::Selection);
                }
            },
        );
        b.watch(
            move |r| {
                let threads = r.with(app.composer.pending, |pending| {
                    pending.keys().cloned().collect::<Vec<_>>()
                });
                threads
                    .into_iter()
                    .filter_map(|id| {
                        let events = SharedEvents::from(app.data.thread(r, &id)?.as_ref());
                        Some((id, events))
                    })
                    .collect::<Vec<_>>()
            },
            move |w, projections, _| {
                for (id, events) in projections {
                    app.reconcile_messages(w, id, &events.events);
                }
            },
        );
        let (save, mut settings) = channel();
        b.watch(
            move |r| r.get(app.appearance.theme),
            move |_, theme, previous| {
                if previous.is_some() {
                    let _ = save.send(theme.clone());
                }
            },
        );
        let host = platform.clone();
        b.spawn("Save appearance", move |task| async move {
            while let Some(theme) = task.recv(&mut settings).await {
                let host = host.clone();
                if let Err(error) = task.background(move || host.save_theme(&theme)).await {
                    task.write(|w| app.report(w, error));
                }
            }
        });
        let initial = runtime.reactive().snapshot();
        let selection = b
            .sample(app.layout.current)
            .filter(|id| initial.catalog.threads.contains_key(id));
        b.spawn("Restore thread selection", move |task| async move {
            task.write(|w| {
                w.set_if_changed(app.layout.current, selection.clone());
                app.layout.thread_history.replace(w, selection.clone());
                if let Some(id) = selection {
                    app.open_selection(w, &id);
                }
            });
        });
        let mut last_diff_key = None::<(String, String, Option<u64>)>;
        b.watch(
            move |r| {
                let id = r.get(app.layout.current)?;
                let thread = app.data.thread(r, &id)?;
                let workspace = thread.meta.as_ref()?.workspace_id.as_ref()?.clone();
                let settled = matches!(thread.phase, AgentPhase::Idle | AgentPhase::Dormant);
                let latest = thread.events.iter().next_back();
                let seq = match latest {
                    Some((&seq, _)) if settled => Some(seq),
                    Some((&seq, event))
                        if matches!(event.as_ref(), ThreadEvent::ToolResult { .. }) =>
                    {
                        Some(seq)
                    }
                    None => None,
                    Some(_) => {
                        let has_cached = r.with(app.workspace_info, |data| data.contains_key(&id));
                        if has_cached {
                            return None;
                        }
                        None
                    }
                };
                Some((id, workspace, seq))
            },
            move |w, state, _| {
                let Some(key) = state else { return };
                if last_diff_key.as_ref() == Some(key) {
                    return;
                }
                last_diff_key = Some(key.clone());
                let (thread, _, _) = key;
                let runtime = app.runtime(w);
                let id = thread.clone();
                let thread = id.clone();
                w.spawn_in(app.scope, "Workspace status", move |task| async move {
                    if let Ok(diff) = runtime.workspace_diff(&id, DiffScope::Uncommitted).await {
                        task.write(|w| {
                            w.mutate(app.workspace_info, |data| {
                                if data.get(&thread).is_some_and(|current| **current == diff) {
                                    return false;
                                }
                                data.insert(thread, Arc::new(diff));
                                true
                            });
                        });
                    }
                });
            },
        );
        app
    }

    pub fn local_device(&self, r: &mut ReadCx<'_>) -> DeviceId {
        r.with(self.runtime, RuntimeHandle::device_id)
    }

    pub fn remote_workspace_has_no_path(&self, r: &mut ReadCx<'_>, thread: &str) -> bool {
        let Some(workspace) = self.data.workspace(r, thread) else {
            return false;
        };
        let local = self.local_device(r);
        let Some((host, _)) = workspace.select_checkout(local) else {
            return false;
        };
        host != local
            && r.with(self.data.catalog, |catalog| {
                !catalog
                    .devices
                    .iter()
                    .any(|(id, device)| device.id == host && catalog.peer_paths.contains_key(id))
            })
    }

    pub fn runtime(&self, w: &mut WriteCx<'_>) -> RuntimeHandle {
        w.get(self.runtime)
    }

    pub fn platform(&self, r: &mut ReadCx<'_>) -> Arc<dyn PlatformBridge> {
        r.get(self.platform)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use octara_inspect::HeadlessDriver;

    use super::*;

    fn counted_memo<T: 'static + PartialEq>(
        b: &mut BuildCx<'_>,
        compute: impl Fn(&mut ReadCx<'_>) -> T + 'static,
    ) -> (Memo<T>, Rc<Cell<usize>>) {
        let evaluations = Rc::new(Cell::new(0));
        let count = evaluations.clone();
        let memo = b.memo(move |r| {
            count.set(count.get() + 1);
            compute(r)
        });
        (memo, evaluations)
    }

    #[test]
    fn appearance_store_only_recomputes_memos_that_read_the_changed_field() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let settings = ThemeSettings::default();
        let (theme, (active_theme, active_evaluations), (prose_theme, prose_evaluations)) = app
            .build(|b| {
                let appearance = AppearanceState::new(b, settings.clone());
                let active = counted_memo(
                    b,
                    AppearanceState::compute_active_theme(
                        appearance.theme,
                        appearance.scheme,
                        appearance.reduce_motion,
                    ),
                );
                let prose = counted_memo(
                    b,
                    crate::prose::compute_theme(
                        appearance.theme,
                        appearance.scheme,
                        appearance.content_zoom,
                    ),
                );
                (appearance.theme, active, prose)
            })
            .unwrap();
        let evaluations = || (active_evaluations.get(), prose_evaluations.get());
        let initial_theme = app.update(|w| w.get(active_theme)).unwrap();
        assert_eq!(evaluations(), (1, 1));

        let code_size = settings.code_font_size + 1;
        let new_code_size = app
            .update(|w| {
                w.set(theme.code_font_size(), code_size);
                w.get(prose_theme).code_size
            })
            .unwrap();
        assert_eq!(new_code_size, f32::from(code_size));
        assert_eq!(evaluations(), (1, 2));

        let updated_theme = app
            .update(|w| {
                w.set(theme.ui_font_size(), settings.ui_font_size + 1);
                w.get(active_theme)
            })
            .unwrap();
        assert_ne!(updated_theme, initial_theme);
        assert_eq!(evaluations(), (2, 2));

        let selected = app
            .update(|w| {
                w.set(theme.appearance(), crate::theme::AppearanceMode::Dark);
                w.get(active_theme).scheme
            })
            .unwrap();
        assert_eq!(selected, ColorScheme::Dark);
        assert_eq!(evaluations(), (3, 3));
    }
}
