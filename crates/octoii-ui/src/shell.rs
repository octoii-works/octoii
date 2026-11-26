use std::{collections::BTreeMap, future::Future, path::PathBuf, sync::Arc, time::Duration};

use octara::prelude::*;
use octara_kit::{
    ButtonVariant, DialogOptions, Size as ControlSize, button, dialog, headless::DialogState,
    splitter, text_field,
};
use octoii_core::{
    agent::{AgentPhase, ApprovalResolution, InboxItem, MessagePart, UserMessage},
    llm::InputContent,
    permissions::Mode,
    view::ViewRef,
};
use octoii_runtime::{
    DeviceId, ModelInfo, NewThread, RuntimeHandle,
    workspace::{DiffScope, WorkspaceDiff},
};

use crate::{
    PlatformBridge,
    bridge::Bridge,
    panel::{self, PanelState},
    theme::{AppearanceMode, ThemeSettings, ThemeVariant},
};

const FILL: Length = rel(1.0);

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

#[derive(Clone, Copy)]
enum SendKind {
    Send,
    Queue,
}

#[derive(Clone)]
pub(crate) struct Attachment {
    pub name: String,
    pub content: InputContent,
}

#[derive(Clone, Copy)]
pub(crate) struct App {
    runtime: Signal<RuntimeHandle>,
    platform: Signal<Arc<dyn PlatformBridge>>,
    pub data: Bridge,
    pub scope: ScopeId,
    pub current: Signal<Option<String>>,
    pub section: Signal<Section>,
    pub compact: Memo<bool>,
    pub sidebar_open: Signal<bool>,
    pub panel_open: Signal<bool>,
    pub panel_filled: Signal<bool>,
    pub panel: PanelState,
    pub details_open: Signal<bool>,
    pub commands_open: Signal<bool>,
    pub draft: Signal<String>,
    drafts: Signal<BTreeMap<String, String>>,
    pub references: Signal<BTreeMap<String, Vec<ViewRef>>>,
    pub attachments: Signal<BTreeMap<String, Vec<Attachment>>>,
    pub models: Signal<Vec<ModelInfo>>,
    pub model: Signal<String>,
    pub mode: Signal<Mode>,
    pub workspace: Signal<Option<String>>,
    pub workspace_info: Signal<BTreeMap<String, Arc<WorkspaceDiff>>>,
    pub theme: Signal<ThemeSettings>,
    pub system: Signal<ThemeVariant>,
    pub launch_agent: Signal<Option<bool>>,
    pub last_sync: Signal<Option<String>>,
    error: Signal<Option<String>>,
    creating: Signal<bool>,
    title: Signal<String>,
    new_model: Signal<String>,
}

impl App {
    fn new(
        b: &mut BuildCx<'_>,
        runtime: RuntimeHandle,
        platform: Arc<dyn PlatformBridge>,
        theme: ThemeSettings,
        system: ThemeVariant,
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
        let app = Self {
            data,
            scope: b.scope(),
            runtime: b.signal(runtime.clone()),
            platform: b.signal(platform.clone()),
            current: b.persisted("octoii.selected-thread", || None),
            section: b.signal(Section::Thread),
            compact,
            sidebar_open: b.persisted("octoii.sidebar-open", || true),
            panel_open: b.persisted("octoii.panel-open", || false),
            panel_filled: b.persisted("octoii.panel-filled", || false),
            panel: PanelState::new(b),
            details_open: b.signal(false),
            commands_open: b.signal(false),
            draft: b.persisted("octoii.composer", String::new),
            drafts: b.persisted("octoii.drafts", BTreeMap::new),
            references: b.persisted("octoii.references", BTreeMap::new),
            attachments: b.signal(BTreeMap::new()),
            models: b.signal(RuntimeHandle::models()),
            model: b.signal(model.clone()),
            mode: b.signal(Mode::Default),
            workspace: b.signal(None),
            workspace_info: b.signal(BTreeMap::new()),
            theme: b.signal(theme),
            system: b.signal(system),
            launch_agent: b.signal(launch_agent),
            last_sync: b.signal(None),
            error: b.signal(None),
            creating: b.signal(false),
            title: b.signal(String::new()),
            new_model: b.signal(model),
        };
        b.watch(
            move |r| r.get(compact),
            move |w, compact, previous| {
                if *compact || previous.is_some() {
                    w.set_if_changed(app.sidebar_open, !compact);
                }
            },
        );
        let (save, mut settings) = channel();
        b.watch(
            move |r| r.get(app.theme),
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
                if task
                    .write(|w| w.set_if_changed(app.system, theme))
                    .is_none()
                {
                    break;
                }
            }
        });
        let initial = runtime.reactive().snapshot();
        let selection = b
            .sample(app.current)
            .filter(|id| initial.catalog.threads.contains_key(id))
            .or_else(|| {
                initial
                    .catalog
                    .threads
                    .values()
                    .filter(|t| !t.archived)
                    .max_by_key(|t| t.updated_hlc)
                    .map(|thread| thread.id.clone())
            });
        if let Some(id) = selection {
            b.spawn("Restore thread selection", move |task| async move {
                task.write(|w| {
                    w.set_if_changed(app.current, Some(id.clone()));
                    app.open_selection(w, &id);
                });
            });
        }
        b.watch(
            move |r| {
                let id = r.get(app.current)?;
                let thread = app.data.thread(r, &id)?;
                let workspace = thread.meta.as_ref()?.workspace_id.as_ref()?;
                Some((
                    id,
                    workspace.clone(),
                    thread.events.keys().next_back().copied(),
                ))
            },
            move |w, state, _| {
                if let Some((thread, _, _)) = state {
                    let runtime = app.runtime(w);
                    let id = thread.clone();
                    let thread = id.clone();
                    w.spawn_in(app.scope, "Workspace status", move |task| async move {
                        if let Ok(diff) = runtime.workspace_diff(&id, DiffScope::Uncommitted).await
                        {
                            task.write(|w| {
                                w.update(app.workspace_info, |data| {
                                    data.insert(thread, Arc::new(diff));
                                })
                            });
                        }
                    });
                }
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
        let system = r.get(self.system);
        r.with(self.theme, |theme| theme.active(system).color(token))
    }

    pub fn code_family(&self, r: &mut ReadCx<'_>) -> FontFamilyToken {
        let system = r.get(self.system);
        r.with(self.theme, |theme| theme.active(system).code_family())
    }

    pub fn report(&self, w: &mut WriteCx<'_>, error: impl ToString) {
        w.set(self.error, Some(error.to_string()));
    }

    pub fn run<T: 'static, E: std::fmt::Display + 'static>(
        &self,
        w: &mut WriteCx<'_>,
        label: &'static str,
        work: impl Future<Output = Result<T, E>> + 'static,
        done: impl FnOnce(&mut WriteCx<'_>, T) + 'static,
    ) {
        let app = *self;
        w.spawn_in(self.scope, label, move |task| async move {
            let result = work.await;
            task.write(move |w| match result {
                Ok(value) => done(w, value),
                Err(error) => app.report(w, error),
            });
        });
    }

    pub fn navigate(&self, w: &mut WriteCx<'_>, section: Section) {
        w.set(self.section, section);
        if section != Section::Thread {
            w.set(self.panel_open, false);
            w.set(self.details_open, false);
        }
        if w.get(self.compact) {
            w.set(self.sidebar_open, false);
        }
    }

    pub fn select(&self, w: &mut WriteCx<'_>, id: &str) {
        self.navigate(w, Section::Thread);
        if w.get(self.current).as_deref() == Some(id) {
            return;
        }
        if let Some(previous) = w.get(self.current) {
            let draft = w.get(self.draft);
            w.update(self.drafts, |drafts| {
                drafts.insert(previous, draft);
            });
        }
        let draft = w.read(|r| {
            r.with(self.drafts, |drafts| {
                drafts.get(id).cloned().unwrap_or_default()
            })
        });
        w.set(self.draft, draft);
        w.set(self.details_open, false);
        w.set(self.current, Some(id.to_owned()));
        self.open_selection(w, id);
    }

    fn open_selection(&self, w: &mut WriteCx<'_>, id: &str) {
        let runtime = self.runtime(w);
        let app = *self;
        let id = id.to_owned();
        let id_for_open = id.clone();
        let connection = runtime.clone();
        self.run(
            w,
            "Open thread",
            async move {
                runtime.open_thread(&id_for_open).await?;
                let snapshot = runtime.reactive().snapshot();
                Ok::<_, octoii_runtime::Error>(
                    snapshot
                        .threads
                        .get(&id_for_open)
                        .and_then(|thread| thread.meta.clone()),
                )
            },
            move |w, meta| {
                if w.get(app.current).as_deref() == Some(&id) {
                    if let Some(meta) = meta {
                        w.set(app.model, meta.model);
                        w.set(app.mode, meta.mode);
                        w.set(app.workspace, meta.workspace_id);
                    }
                    app.run(
                        w,
                        "Focus thread",
                        async move { connection.focus_thread(Some(id)).await },
                        |_, ()| {},
                    );
                }
            },
        );
    }

    pub fn resolve(&self, w: &mut WriteCx<'_>, thread: &str, resolution: ApprovalResolution) {
        let runtime = self.runtime(w);
        let thread = thread.to_owned();
        self.run(
            w,
            "Resolve approval",
            async move { runtime.resolve_approval(&thread, resolution).await },
            |_, _| {},
        );
    }

    pub fn set_archived(&self, w: &mut WriteCx<'_>, thread: &str, archived: bool) {
        let runtime = self.runtime(w);
        let thread = thread.to_owned();
        self.run(
            w,
            "Set thread archive state",
            async move { runtime.set_archived(&thread, archived).await },
            |_, ()| {},
        );
    }

    pub fn stage_ref(&self, w: &mut WriteCx<'_>, thread: &str, reference: ViewRef) {
        w.update(self.references, |refs| {
            let refs = refs.entry(thread.to_owned()).or_default();
            if !refs.contains(&reference) {
                refs.push(reference);
            }
        });
    }

    pub fn attach(&self, w: &mut WriteCx<'_>, thread: &str, path: PathBuf) {
        let runtime = self.runtime(w);
        let thread = thread.to_owned();
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let id = thread.clone();
        self.add_attachment(w, thread, name, async move {
            runtime.attach_path(&id, path).await
        });
    }

    pub fn attach_picked(&self, w: &mut WriteCx<'_>, thread: &str, file: PickedFile) {
        let runtime = self.runtime(w);
        let id = thread.to_owned();
        self.add_attachment(w, thread.to_owned(), file.name.clone(), async move {
            runtime
                .attach_file(&id, file.name, file.media_type, file.bytes)
                .await
        });
    }

    fn add_attachment(
        &self,
        w: &mut WriteCx<'_>,
        thread: String,
        name: String,
        work: impl Future<Output = octoii_runtime::Result<InputContent>> + 'static,
    ) {
        let attachments = self.attachments;
        self.run(w, "Attach file", work, move |w, content| {
            w.update(attachments, |files| {
                files
                    .entry(thread)
                    .or_default()
                    .push(Attachment { name, content })
            });
        });
    }

    pub fn submit(&self, w: &mut WriteCx<'_>, thread: &str) {
        self.send(w, thread, SendKind::Send);
    }

    pub fn queue(&self, w: &mut WriteCx<'_>, thread: &str) {
        self.send(w, thread, SendKind::Queue);
    }

    fn send(&self, w: &mut WriteCx<'_>, thread: &str, kind: SendKind) {
        let thread = thread.to_owned();
        let draft = w.get(self.draft);
        let references = w.read(|r| {
            r.with(self.references, |refs| {
                refs.get(&thread).cloned().unwrap_or_default()
            })
        });
        let files = w.read(|r| {
            r.with(self.attachments, |files| {
                files.get(&thread).cloned().unwrap_or_default()
            })
        });
        let mut parts = Vec::new();
        if !draft.trim().is_empty() {
            parts.push(MessagePart::Content(InputContent::text(draft.clone())));
        }
        parts.extend(references.iter().cloned().map(MessagePart::ViewRef));
        parts.extend(
            files
                .iter()
                .map(|file| MessagePart::Content(file.content.clone())),
        );
        if parts.is_empty() {
            return;
        }
        let runtime = self.runtime(w);
        let active_view = w.read(|r| panel::active_context(r, self, &thread));
        let message = UserMessage {
            parts,
            active_view,
            sender_device: runtime.device_id(),
        };
        let current = w.read(|r| self.data.thread(r, &thread));
        if current
            .as_ref()
            .is_some_and(|state| state.pending_approval.is_some())
        {
            return;
        }
        let active = current.as_ref().is_some_and(|state| {
            matches!(
                state.phase,
                AgentPhase::RunningLlm | AgentPhase::RunningTools
            )
        });
        let model = w.get(self.model);
        let mode = w.get(self.mode);
        let changed = current
            .and_then(|state| state.meta.clone())
            .is_some_and(|meta| (meta.model, meta.mode) != (model.clone(), mode));
        w.set(self.draft, String::new());
        w.update(self.references, |stored| {
            stored.remove(&thread);
        });
        w.update(self.attachments, |stored| {
            stored.remove(&thread);
        });
        let app = *self;
        w.spawn_in(self.scope, "Send message", move |task| async move {
            let result = async {
                if matches!(kind, SendKind::Queue) {
                    runtime
                        .queue(&thread, InboxItem::SubmitMessage(message))
                        .await
                } else if active {
                    runtime.steer(&thread, message).await.map(|_| ())
                } else {
                    if changed {
                        runtime.configure_thread(&thread, model, mode).await?;
                    }
                    runtime.submit(&thread, message).await.map(|_| ())
                }
            }
            .await;
            if let Err(error) = result {
                task.write(move |w| {
                    app.report(w, error);
                    if w.get(app.current).as_deref() == Some(&thread) && w.get(app.draft).is_empty()
                    {
                        w.set(app.draft, draft);
                    } else {
                        w.update(app.drafts, |drafts| {
                            drafts.entry(thread.clone()).or_insert(draft);
                        });
                    }
                    w.update(app.references, |stored| {
                        stored.entry(thread.clone()).or_default().extend(references)
                    });
                    w.update(app.attachments, |stored| {
                        stored.entry(thread).or_default().extend(files)
                    });
                });
            }
        });
    }

    pub fn stop(&self, w: &mut WriteCx<'_>, thread: &str) {
        let runtime = self.runtime(w);
        let thread = thread.to_owned();
        self.run(
            w,
            "Stop thread",
            async move { runtime.cancel(&thread).await },
            |_, _| {},
        );
    }

    pub fn sync(&self, w: &mut WriteCx<'_>) {
        let runtime = self.runtime(w);
        let status = self.last_sync;
        self.run(
            w,
            "Sync profile",
            async move { runtime.sync_now().await },
            move |w, ()| {
                w.set(status, Some("Just now".into()));
            },
        );
    }

    pub fn launch_agent(&self, w: &mut WriteCx<'_>, action: LaunchAgentAction) {
        let bridge = w.read(|r| self.platform(r));
        let app = *self;
        w.spawn_in(self.scope, "Manage LaunchAgent", move |task| async move {
            let result = task
                .background(move || {
                    match action {
                        LaunchAgentAction::Install => bridge.install_launch_agent(),
                        LaunchAgentAction::Uninstall => bridge.uninstall_launch_agent(),
                    }?;
                    bridge.launch_agent_installed()
                })
                .await;
            task.write(|w| match result {
                Ok(status) => w.set(app.launch_agent, status),
                Err(error) => app.report(w, error),
            });
        });
    }

    pub fn set_appearance(&self, w: &mut WriteCx<'_>, appearance: AppearanceMode) {
        w.update(self.theme, |theme| theme.appearance = appearance);
    }

    fn create(&self, w: &mut WriteCx<'_>) {
        let title = w.get(self.title);
        let model = w.get(self.new_model);
        let mode = w.get(self.mode);
        let workspace = w.get(self.workspace);
        if title.trim().is_empty() || model.trim().is_empty() {
            return;
        }
        w.set(self.creating, false);
        let runtime = self.runtime(w);
        let app = *self;
        self.run(
            w,
            "New thread",
            async move {
                match workspace {
                    Some(workspace) => {
                        runtime
                            .create_thread_in_workspace(title, model, workspace, mode)
                            .await
                    }
                    None => {
                        runtime
                            .create_thread(NewThread {
                                title,
                                model,
                                mode,
                                workspace: None,
                            })
                            .await
                    }
                }
            },
            move |w, summary| app.select(w, &summary.id),
        );
    }
}

pub(crate) fn root(
    b: &mut BuildCx<'_>,
    runtime: RuntimeHandle,
    platform: Arc<dyn PlatformBridge>,
    theme: ThemeSettings,
    system: ThemeVariant,
) -> View {
    let app = App::new(b, runtime, platform, theme, system);
    let panel_width = b.persisted("octoii.panel-width", || 430.0_f32);
    let viewport = b.viewport();
    let width = b.binding(
        move |r| -r.get(panel_width),
        move |w, value: f32| {
            let size = w.get(viewport);
            w.set(
                panel_width,
                (-value).clamp(300.0, (size.width - 540.0).max(300.0)),
            );
        },
    );
    b.menus(|_| {
        vec![
            Menu {
                name: "File".into(),
                items: vec![
                    menu("New Thread", "octoii.new", "mod+n"),
                    menu("Close Window", "octoii.close", "mod+w"),
                ],
            },
            Menu {
                name: "View".into(),
                items: vec![
                    menu("Command Palette", "octoii.commands", "mod+k"),
                    menu("Toggle Sidebar", "octoii.sidebar", "mod+b"),
                    menu("Toggle Views", "octoii.panel", "mod+alt+b"),
                ],
            },
            Menu {
                name: "Thread".into(),
                items: vec![
                    menu("Focus Composer", "octoii.focus", "mod+l"),
                    menu("Stop", "octoii.stop", "mod+."),
                ],
            },
        ]
    });
    for (shortcut, command) in [
        ("mod+n", "octoii.new"),
        ("mod+k", "octoii.commands"),
        ("mod+b", "octoii.sidebar"),
        ("mod+alt+b", "octoii.panel"),
        ("mod+l", "octoii.focus"),
        ("mod+.", "octoii.stop"),
        ("mod+w", "octoii.close"),
    ] {
        b.on_chord(shortcut.parse().expect("valid app shortcut"), move |w| {
            w.request_command(command)
        });
    }
    col()
        .test_id("octoii")
        .size(FILL)
        .style_with(move |r, style| {
            let system = r.get(app.system);
            let family = r.with(app.theme, |theme| theme.active(system).ui_family());
            style
                .bg(app.color(r, ColorToken::Background))
                .text_color(app.color(r, ColorToken::Text))
                .text_family(family)
        })
        .on_command("octoii.new", move |w| {
            w.set(app.title, String::new());
            let model = w.get(app.data.catalog).preferences.model().to_owned();
            w.set(app.new_model, model);
            w.set(app.creating, true);
        })
        .on_command("octoii.commands", move |w| {
            w.update(app.commands_open, |open| *open = !*open)
        })
        .on_command("octoii.sidebar", move |w| {
            w.update(app.sidebar_open, |open| *open = !*open)
        })
        .on_command("octoii.panel", move |w| {
            w.update(app.panel_open, |open| *open = !*open)
        })
        .on_command("octoii.focus", move |w| w.focus("composer"))
        .on_command("octoii.stop", move |w| {
            if let Some(thread) = w.get(app.current) {
                app.stop(w, &thread);
            }
        })
        .on_command("octoii.close", |w| {
            if let Some(window) = w.window_id() {
                w.close_window(window);
            }
        })
        .on_command("navigation.back", move |w| {
            if w.get(app.panel_open) {
                w.set(app.panel_open, false);
            } else if w.get(app.sidebar_open) && w.get(app.compact) {
                w.set(app.sidebar_open, false);
            } else {
                app.navigate(w, Section::Thread);
            }
        })
        .child(
            row()
                .grow(1.0)
                .min_h(0.0)
                .child(show(
                    move |r| r.get(app.sidebar_open) && !r.get(app.compact),
                    move |b| crate::sidebar::sidebar(b, app).w(246.0).shrink(0.0).h(FILL),
                ))
                .child(show(
                    move |r| {
                        !(r.get(app.panel_open) && (r.get(app.compact) || r.get(app.panel_filled)))
                    },
                    move |_| {
                        col()
                            .grow(1.0)
                            .basis(0.0)
                            .min_w(0.0)
                            .min_h(0.0)
                            .child(keyed(
                                move |r| format!("{:?}", r.get(app.section)),
                                move |b, section| match section.as_str() {
                                    "Triage" => crate::triage::triage(b, app),
                                    "Settings" => crate::settings::settings(b, app),
                                    "Automations" => crate::settings::automations(b, app),
                                    "Integrations" => crate::settings::integrations(b, app),
                                    _ => crate::thread::conversation(b, app),
                                },
                            ))
                    },
                ))
                .child(show(
                    move |r| {
                        r.get(app.panel_open) && !r.get(app.compact) && !r.get(app.panel_filled)
                    },
                    move |b| splitter(b, "panel-splitter", width),
                ))
                .child(show(
                    move |r| r.get(app.panel_open),
                    move |b| {
                        panel::panel(b, app)
                            .h(FILL)
                            .min_w(0.0)
                            .style_with(move |r, style| {
                                if r.get(app.compact) || r.get(app.panel_filled) {
                                    style.grow(1.0).basis(0.0)
                                } else {
                                    style
                                        .w(r.get(panel_width)
                                            .min((r.get(viewport).width - 540.0).max(300.0)))
                                        .shrink(0.0)
                                }
                            })
                    },
                )),
        )
        .child(show(
            move |r| r.get(app.error).is_some(),
            move |_| {
                row()
                    .test_id("runtime-error")
                    .align(AlignItems::Center)
                    .gap(8.0)
                    .p(8.0)
                    .style_with(move |r, style| style.bg(app.color(r, ColorToken::Surface)))
                    .child(text(bind(move |r| r.get(app.error).unwrap_or_default())).grow(1.0))
                    .child(
                        button("Dismiss", ControlSize::Sm, ButtonVariant::Ghost)
                            .on_press(move |w| w.set(app.error, None)),
                    )
            },
        ))
        .child(compact_sidebar(b, app))
        .child(show(
            move |r| r.get(app.compact) && !r.get(app.sidebar_open) && !r.get(app.panel_open),
            move |_| {
                el().test_id("sidebar-edge")
                    .position(Position::Absolute)
                    .left(0.0)
                    .top(64.0)
                    .bottom(104.0)
                    .w(12.0)
                    .a11y_hidden()
                    .on_drag(move |w, event| {
                        if event.displacement.x > 42.0 {
                            w.set_if_changed(app.sidebar_open, true);
                        }
                    })
            },
        ))
        .child(new_thread(b, app))
        .child(crate::palette::palette(b, app))
        .into()
}

fn menu(label: &str, command: &str, shortcut: &str) -> MenuItem {
    MenuItem::Action {
        id: command.into(),
        label: label.into(),
        enabled: true,
        checked: None,
        shortcut: Some(shortcut.into()),
    }
}

fn compact_sidebar(b: &mut BuildCx<'_>, app: App) -> View {
    let open = b.binding(
        move |r| r.get(app.compact) && r.get(app.sidebar_open),
        move |w, open| w.set(app.sidebar_open, open),
    );
    let drawer = DialogState::controlled(open);
    drawer
        .root(
            el().position(Position::Absolute).size(0.0).a11y_hidden(),
            move |b| {
                let viewport = b.viewport();
                let sidebar = crate::sidebar::sidebar(b, app);
                row()
                    .position(Position::Absolute)
                    .inset(0.0)
                    .size(FILL)
                    .child(
                        drawer.backdrop(
                            el().position(Position::Absolute)
                                .inset(0.0)
                                .size(FILL)
                                .bg(Color::BLACK.multiply_alpha(0.24)),
                        ),
                    )
                    .child(
                        drawer.panel(
                            col()
                                .test_id("sidebar-drawer")
                                .label("Threads")
                                .h(FILL)
                                .shrink(0.0)
                                .style_with(move |r, style| {
                                    style.w((r.get(viewport).width - 40.0).clamp(200.0, 310.0))
                                })
                                .child(sidebar),
                        ),
                    )
            },
        )
        .into()
}

fn new_thread(b: &mut BuildCx<'_>, app: App) -> View {
    let open = b.binding(
        move |r| r.get(app.creating),
        move |w, open| w.set(app.creating, open),
    );
    dialog(
        "new-thread",
        "New thread",
        open,
        DialogOptions::default(),
        move |b| {
            let title = b.binding(
                move |r| r.get(app.title),
                move |w, title| w.set(app.title, title),
            );
            let model = b.binding(
                move |r| r.get(app.new_model),
                move |w, model| w.set(app.new_model, model),
            );
            col()
                .gap(10.0)
                .child(
                    text_field(title)
                        .test_id("new-thread-title")
                        .label("Title")
                        .placeholder("Thread title")
                        .autofocus(),
                )
                .child(
                    text_field(model)
                        .test_id("new-thread-model")
                        .label("Model")
                        .placeholder("provider/model"),
                )
                .child(crate::settings::workspace_picker(b, app))
                .child(
                    button("Create thread", ControlSize::Md, ButtonVariant::Primary)
                        .test_id("create-thread")
                        .on_press(move |w| app.create(w)),
                )
        },
    )
}
