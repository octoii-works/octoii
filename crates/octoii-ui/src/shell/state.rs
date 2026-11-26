use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use octara::prelude::*;
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent, UserMessage},
    llm::InputContent,
    permissions::Mode,
    view::ViewRef,
};
use octoii_runtime::{
    DeviceId, ModelInfo, RuntimeHandle,
    workspace::{DiffScope, WorkspaceDiff},
};

use super::FILL;
use crate::{
    PlatformBridge,
    bridge::Bridge,
    panel::PanelState,
    theme::{ThemeSettings, ThemeVariant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Section {
    Thread,
    Triage,
    Settings,
    Automations,
    Integrations,
}

#[derive(Clone, Copy)]
pub(crate) enum LaunchAgentAction {
    Install,
    Uninstall,
}

#[derive(Clone)]
pub(crate) struct Attachment {
    pub name: String,
    pub content: InputContent,
}

#[derive(Clone)]
pub(crate) enum DraftFile {
    Path(PathBuf),
    Picked(Arc<PickedFile>),
}

impl DraftFile {
    pub(crate) fn name(&self) -> String {
        match self {
            Self::Path(path) => path.file_name().map_or_else(
                || "Attachment".into(),
                |name| name.to_string_lossy().into_owned(),
            ),
            Self::Picked(file) => file.name.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct QueuedMessage {
    pub(super) id: u64,
    pub(super) after: Option<u64>,
    pub(super) message: UserMessage,
}

impl QueuedMessage {
    pub(crate) fn summary(&self) -> String {
        self.message
            .parts
            .iter()
            .find_map(|part| match part {
                MessagePart::Content(InputContent::InputText { text }) if !text.is_empty() => {
                    Some(text.trim().to_owned())
                }
                _ => None,
            })
            .unwrap_or_else(|| "Attachments".into())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LayoutState {
    pub current: Signal<Option<String>>,
    pub section: Signal<Section>,
    pub compact: Memo<bool>,
    pub sidebar_open: Signal<bool>,
    pub panel_open: Signal<bool>,
    pub panel_filled: Signal<bool>,
    pub panel: PanelState,
    pub details_float: Signal<bool>,
    pub commands_open: Signal<bool>,
    pub settings_open: Signal<bool>,
}

impl LayoutState {
    fn new(b: &mut BuildCx<'_>, compact: Memo<bool>) -> Self {
        Self {
            current: b.persisted("octoii.selected-thread", || None),
            section: b.signal(Section::Thread),
            compact,
            sidebar_open: b.persisted("octoii.sidebar-open", || true),
            panel_open: b.persisted("octoii.panel-open", || false),
            panel_filled: b.persisted("octoii.panel-filled", || false),
            panel: PanelState::new(b),
            details_float: b.persisted("octoii.details-float", || true),
            commands_open: b.signal(false),
            settings_open: b.signal(false),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct NewThreadDraft {
    pub text: Signal<String>,
    pub model: Signal<String>,
    pub mode: Signal<Mode>,
    pub files: Signal<Vec<DraftFile>>,
    pub sending: Signal<bool>,
}

#[derive(Clone, Copy)]
pub(crate) struct ComposerState {
    pub text: Signal<String>,
    pub(super) saved: Signal<BTreeMap<String, String>>,
    pub references: Signal<BTreeMap<String, Vec<ViewRef>>>,
    pub attachments: Signal<BTreeMap<String, Vec<Attachment>>>,
    pub queued: Signal<BTreeMap<String, Vec<QueuedMessage>>>,
    pub(super) queue_seq: Signal<u64>,
    pub models: Signal<Vec<ModelInfo>>,
    pub model: Signal<String>,
    pub mode: Signal<Mode>,
    pub workspace: Signal<Option<String>>,
    pub saving_effort: Signal<bool>,
    pub new_thread: NewThreadDraft,
}

impl ComposerState {
    fn new(b: &mut BuildCx<'_>, model: String) -> Self {
        Self {
            text: b.persisted("octoii.composer", String::new),
            saved: b.persisted("octoii.drafts", BTreeMap::new),
            references: b.persisted("octoii.references", BTreeMap::new),
            attachments: b.signal(BTreeMap::new()),
            queued: b.signal(BTreeMap::new()),
            queue_seq: b.signal(0),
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
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AppearanceState {
    pub theme: Signal<ThemeSettings>,
    pub system: Signal<ThemeVariant>,
    pub prose_theme: Memo<crate::prose::ProseTheme>,
    system_reduce_motion: Signal<bool>,
    pub window_material: WindowMaterial,
}

#[derive(Clone, Copy)]
pub(crate) struct StatusState {
    pub launch_agent: Signal<Option<bool>>,
    pub last_sync: Signal<Option<String>>,
    pub(super) error: Signal<Option<String>>,
}

#[derive(Clone, Copy)]
pub(crate) struct App {
    runtime: Signal<RuntimeHandle>,
    platform: Signal<Arc<dyn PlatformBridge>>,
    pub data: Bridge,
    pub scope: ScopeId,
    pub layout: LayoutState,
    pub composer: ComposerState,
    pub appearance: AppearanceState,
    pub workspace_info: Signal<BTreeMap<String, Arc<WorkspaceDiff>>>,
    pub status: StatusState,
}

impl App {
    pub(super) fn new(
        b: &mut BuildCx<'_>,
        runtime: RuntimeHandle,
        platform: Arc<dyn PlatformBridge>,
        theme: ThemeSettings,
        system: ThemeVariant,
        window_material: WindowMaterial,
    ) -> Self {
        let launch_agent = platform.launch_agent_installed().ok().flatten();
        let breakpoint = b.breakpoint();
        let compact = b.memo(move |r| r.get(breakpoint) == Breakpoint::Compact);
        let data = Bridge::bind(b, runtime.clone());
        let model = runtime
            .reactive()
            .snapshot()
            .catalog
            .preferences
            .model()
            .to_owned();
        let theme = b.signal(theme);
        let system = b.signal(system);
        let prose_theme = crate::prose::theme_memo(b, theme, system);
        let app = Self {
            data,
            scope: b.scope(),
            runtime: b.signal(runtime.clone()),
            platform: b.signal(platform.clone()),
            layout: LayoutState::new(b, compact),
            composer: ComposerState::new(b, model),
            workspace_info: b.signal(BTreeMap::new()),
            appearance: AppearanceState {
                theme,
                system,
                prose_theme,
                system_reduce_motion: b.signal(platform.system_reduce_motion()),
                window_material,
            },
            status: StatusState {
                launch_agent: b.signal(launch_agent),
                last_sync: b.signal(None),
                error: b.signal(None),
            },
        };
        b.watch(
            move |r| r.get(compact),
            move |w, compact, previous| {
                if *compact || previous.is_some() {
                    w.set_if_changed(app.layout.sidebar_open, !compact);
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
        b.spawn("System appearance", move |task| async move {
            let mut clock = task.interval(Duration::from_secs(1));
            loop {
                clock.tick().await;
                let theme = platform.system_theme();
                let reduce_motion = platform.system_reduce_motion();
                if task
                    .write(|w| {
                        w.set_if_changed(app.appearance.system, theme);
                        w.set_if_changed(app.appearance.system_reduce_motion, reduce_motion);
                    })
                    .is_none()
                {
                    break;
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
                if let Some(id) = selection {
                    app.open_selection(w, &id);
                }
            });
        });
        let last_diff_key = std::cell::RefCell::new(None::<(String, String, Option<u64>)>);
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
                {
                    let mut last = last_diff_key.borrow_mut();
                    if last.as_ref() == Some(key) {
                        return;
                    }
                    *last = Some(key.clone());
                }
                let (thread, _, _) = key;
                let runtime = app.runtime(w);
                let id = thread.clone();
                let thread = id.clone();
                w.spawn_in(app.scope, "Workspace status", move |task| async move {
                    if let Ok(diff) = runtime.workspace_diff(&id, DiffScope::Uncommitted).await {
                        task.write(|w| {
                            w.update(app.workspace_info, |data| {
                                data.insert(thread, Arc::new(diff));
                            })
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

    pub fn runtime(&self, w: &mut WriteCx<'_>) -> RuntimeHandle {
        w.get(self.runtime)
    }

    pub fn platform(&self, r: &mut ReadCx<'_>) -> Arc<dyn PlatformBridge> {
        r.get(self.platform)
    }

    pub fn color(&self, r: &mut ReadCx<'_>, token: ColorToken) -> Color {
        let system = r.get(self.appearance.system);
        r.with(self.appearance.theme, |theme| {
            theme.active(system).color(token)
        })
    }

    pub fn code_family(&self, r: &mut ReadCx<'_>) -> FontFamilyToken {
        let system = r.get(self.appearance.system);
        r.with(self.appearance.theme, |theme| {
            theme.active(system).code_family()
        })
    }

    pub fn control_motion(&self, r: &mut ReadCx<'_>) -> Curve {
        let system = r.get(self.appearance.system_reduce_motion);
        if r.with(self.appearance.theme, |theme| {
            theme.reduce_motion.enabled(system)
        }) {
            Curve::Instant
        } else {
            Spring::SNAP.into()
        }
    }

    pub fn reading_width(&self, r: &mut ReadCx<'_>, width: f32) -> Length {
        if r.with(self.appearance.theme, |theme| theme.full_width_pages) {
            FILL
        } else {
            px(width)
        }
    }
}
