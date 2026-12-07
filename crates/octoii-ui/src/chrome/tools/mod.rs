use super::*;
use octara_kit::ControlSize;
use octoii_core::{
    Syscall, SyscallReply,
    memory::{MemoryContext, MemoryReply, MemoryRequest, MemoryScope, MemorySummary},
    schedule::{ScheduleReply, ScheduleRequest, ScheduleView},
};

mod memory;
mod schedule;

#[derive(PartialEq)]
struct ToolKey<T>(T);

impl<T> std::fmt::Display for ToolKey<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workspace-tool")
    }
}

#[track_caller]
fn tool_view<K: PartialEq + 'static, V: IntoView + 'static>(
    mut read: impl FnMut(&mut ReadCx<'_>) -> K + 'static,
    mut render: impl FnMut(&mut BuildCx<'_>, &K) -> V + 'static,
) -> View {
    keyed(move |r| ToolKey(read(r)), move |b, key| render(b, &key.0))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Tool {
    Schedules,
    Memory,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Panel {
    tool: Tool,
    pinned: bool,
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct Tools {
    panel: Option<Panel>,
    next_id: u64,
    pending: Option<ToolCall>,
    queued: bool,
    error: Option<String>,
    schedule: schedule::Schedules,
    memory: memory::Memory,
    composer_lookup: Option<ComposerLookup>,
    composer_memory: Option<(ComposerMemoryScope, Arc<[MemorySummary]>)>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct ComposerLookup {
    id: u64,
    scope: ComposerMemoryScope,
    queued: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct ComposerMemoryScope {
    pub(crate) session: SessionId,
    pub(crate) workspace: WorkspaceId,
    pub(crate) instance: ProcInstance,
}

impl ComposerMemoryScope {
    pub(crate) fn from_projection(
        snapshot: &WindowSnapshot,
        host: HostId,
        session: SessionId,
        instance: ProcInstance,
    ) -> Option<Self> {
        if snapshot.unavailable
            || !snapshot.agent_sessions.contains(&session)
            || !snapshot.processes.iter().any(|proc| {
                proc.session_id == session
                    && proc.instance() == instance
                    && proc.host == host
                    && proc.driver.has_entries()
            })
        {
            return None;
        }
        let workspace = snapshot
            .sessions
            .iter()
            .find(|row| row.id == session)?
            .workspace;
        Some(Self {
            session,
            workspace,
            instance,
        })
    }

    fn is_current(self, snapshot: &WindowSnapshot, host: HostId) -> bool {
        Self::from_projection(snapshot, host, self.session, self.instance) == Some(self)
    }
}

impl Tools {
    pub(super) fn in_peek(&self) -> bool {
        self.panel.is_some_and(|panel| !panel.pinned)
    }
}

#[derive(Clone, PartialEq)]
pub struct ToolCall {
    pub id: u64,
    request: Request,
}

impl std::fmt::Debug for ToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCall")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq)]
enum Request {
    Schedule(ScheduleRequest),
    CreateSchedule(schedule::Create),
    Memory(MemoryRequest),
    ComposerMemory(ComposerMemoryScope),
}

impl ToolCall {
    pub fn into_syscall(self, now_ms: u64) -> Syscall {
        match self.request {
            Request::Schedule(request) => Syscall::Schedule { request },
            Request::CreateSchedule(create) => Syscall::Schedule {
                request: create.request(now_ms),
            },
            Request::Memory(request) => Syscall::Memory { request },
            Request::ComposerMemory(scope) => Syscall::Memory {
                request: MemoryRequest::List {
                    context: MemoryContext {
                        workspace: Some(scope.workspace),
                        scope: None,
                    },
                    include_archived: false,
                },
            },
        }
    }
}

impl Shell {
    pub(crate) fn watch_composer_memory(
        self,
        b: &mut BuildCx<'_>,
        scope: ReadSignal<Option<ComposerMemoryScope>>,
    ) {
        let mut requested = None;
        b.watch(
            move |r| {
                (
                    r.get(scope),
                    r.with(self.tools, |tools| tools.composer_lookup.is_none()),
                )
            },
            move |w, &(scope, ready), _| {
                let Some(scope) = scope else {
                    requested = None;
                    return;
                };
                if ready
                    && requested != Some(scope)
                    && w.with(self.security, Option::is_none)
                    && w.with(self.snapshot, |snapshot| {
                        scope.is_current(snapshot, self.host())
                    })
                {
                    w.update(self.tools, |tools| {
                        tools.next_id = tools.next_id.wrapping_add(1);
                        tools.composer_memory = None;
                        tools.composer_lookup = Some(ComposerLookup {
                            id: tools.next_id,
                            scope,
                            queued: true,
                        });
                    });
                    requested = Some(scope);
                }
            },
        );
    }

    pub(crate) fn composer_memory(
        self,
        r: &mut ReadCx<'_>,
        scope: ComposerMemoryScope,
    ) -> Option<Arc<[MemorySummary]>> {
        r.with(self.tools, |tools| {
            let (projected, notes) = tools.composer_memory.as_ref()?;
            (*projected == scope).then(|| notes.clone())
        })
    }

    pub(super) fn run_tool_action(self, w: &mut WriteCx<'_>, action: &Action) -> bool {
        let kind = match action {
            Action::OpenSchedules | Action::NewSchedule => Tool::Schedules,
            Action::OpenMemory => Tool::Memory,
            Action::ClosePeek | Action::Escape
                if w.with(self.state, |s| s.window.overlay().is_none())
                    && w.with(self.tools, Tools::in_peek) =>
            {
                self.close_tool(w);
                return true;
            }
            _ => return false,
        };
        let mut state = w.get(self.state);
        let source = state.window.active_session().map(|session| {
            let proc = state
                .window
                .focused_pane()
                .and_then(|pane| pane.content.instance);
            (session, proc)
        });
        state.window.close_overlay();
        state.window.set_peek(None);
        state.inline_diff = None;
        w.set_if_changed(self.state, state);
        let mut tools = w.get(self.tools);
        let pinned = tools
            .panel
            .is_some_and(|panel| panel.tool == kind && panel.pinned);
        tools.panel = Some(Panel { tool: kind, pinned });
        tools.error = None;
        if *action == Action::NewSchedule {
            tools.schedule.begin_form(source);
        }
        w.set_if_changed(self.tools, tools);
        if kind == Tool::Memory {
            self.load_memory(w);
        }
        true
    }

    fn close_tool(self, w: &mut WriteCx<'_>) {
        let mut tools = w.get(self.tools);
        tools.panel = None;
        w.set_if_changed(self.tools, tools);
    }

    pub(super) fn close_tool_peek(self, w: &mut WriteCx<'_>) {
        if w.with(self.tools, Tools::in_peek) {
            self.close_tool(w);
        }
    }

    fn request_tool(self, w: &mut WriteCx<'_>, request: Request) {
        if w.with(self.security, Option::is_some) {
            return;
        }
        let mut tools = w.get(self.tools);
        if tools.pending.is_some() {
            return;
        }
        tools.next_id = tools.next_id.wrapping_add(1);
        let call = ToolCall {
            id: tools.next_id,
            request,
        };
        tools.pending = Some(call);
        tools.queued = true;
        tools.error = None;
        w.set(self.tools, tools);
    }

    pub(super) fn take_tool(self, w: &mut WriteCx<'_>) -> Option<ToolCall> {
        let mut tools = w.get(self.tools);
        if tools.queued {
            tools.queued = false;
            let call = tools.pending.clone();
            w.set_if_changed(self.tools, tools);
            return call;
        }
        let lookup = tools
            .composer_lookup
            .as_mut()
            .filter(|lookup| lookup.queued)?;
        if w.with(self.security, Option::is_some)
            || !w.with(self.snapshot, |snapshot| {
                lookup.scope.is_current(snapshot, self.host())
            })
        {
            tools.composer_lookup = None;
            w.set_if_changed(self.tools, tools);
            return None;
        }
        lookup.queued = false;
        let call = ToolCall {
            id: lookup.id,
            request: Request::ComposerMemory(lookup.scope),
        };
        w.set_if_changed(self.tools, tools);
        Some(call)
    }

    pub(super) fn tools_anchor(self) -> View {
        show(
            move |r| r.with(self.tools, |tools| !tools.schedule.rows.is_empty()),
            move |_| {
                button(move |r: &mut ReadCx<'_>| {
                    r.with(self.tools, |tools| {
                        format!("Schedules · {}", tools.schedule.rows.len())
                    })
                })
                .test_id("schedules-sidebar-anchor")
                .control_size(ControlSize::Small)
                .ghost()
                .on_tap(move |w| self.run(w, Action::OpenSchedules))
            },
        )
    }

    pub(super) fn peek_content(self, mount: WindowMount) -> View {
        tool_view(
            move |r| {
                r.with(self.tools, |tools| {
                    tools.panel.filter(|panel| !panel.pinned)
                })
            },
            move |b, panel| match panel {
                Some(panel) => self.tool_content(b, *panel),
                None => self.peek_view(mount.clone()).into_view(),
            },
        )
    }

    pub(super) fn tool_pane(self) -> View {
        tool_view(
            move |r| r.with(self.tools, |tools| tools.panel.filter(|panel| panel.pinned)),
            move |b, panel| match panel {
                Some(panel) => vstack()
                    .width(360)
                    .fill_height()
                    .min_height(0)
                    .test_id("workspace-tool-pane")
                    .child(self.tool_content(b, *panel))
                    .into_view(),
                None => vstack().into_view(),
            },
        )
    }

    fn tool_content(self, b: &mut BuildCx<'_>, panel: Panel) -> View {
        use crate::design::{
            controls::{ActionTone, action_button, icon_action},
            theme::GROUPED_RULE,
            tokens::{SPACE_6, SPACE_8, SPACE_12, SPACE_16},
        };
        let title = match panel.tool {
            Tool::Schedules => "Schedules",
            Tool::Memory => "Memory",
        };
        let header = hstack()
            .fill_width()
            .min_width(0)
            .align(Align::Center)
            .spacing(SPACE_6)
            .padding(Edges::xy(SPACE_16, SPACE_8))
            .child(
                text(title)
                    .font(Font::Subheadline)
                    .font_weight(Weight::Medium)
                    .grow(1.)
                    .select_none(),
            )
            .child(action_button(
                if panel.pinned {
                    "workspace-tool-dismiss"
                } else {
                    "workspace-tool-pin"
                },
                if panel.pinned {
                    "Dismiss"
                } else {
                    "Pin in split"
                },
                if panel.pinned {
                    ActionTone::Ghost
                } else {
                    ActionTone::Subtle
                },
                move |w| {
                    if panel.pinned {
                        self.close_tool(w);
                    } else {
                        let mut tools = w.get(self.tools);
                        tools.panel = Some(Panel {
                            pinned: true,
                            ..panel
                        });
                        w.set_if_changed(self.tools, tools);
                    }
                },
            ))
            .child((!panel.pinned).then(|| {
                icon_action(
                    "peek-tool-close",
                    "Close Peek",
                    octara_kit::icons::X,
                    false,
                    move |w| self.close_tool(w),
                )
            }));
        vstack()
            .fill()
            .min_width(0)
            .min_height(0)
            .child(header)
            .child(
                hstack()
                    .fill_width()
                    .height(hairline())
                    .fixed()
                    .background(GROUPED_RULE)
                    .decorative(),
            )
            .child(
                vstack()
                    .grow(1.)
                    .min_width(0)
                    .min_height(0)
                    .padding(Edges::xy(SPACE_16, SPACE_12))
                    .spacing(SPACE_12)
                    .child(
                        caption(move |r: &mut ReadCx<'_>| {
                            r.with(self.tools, |tools| tools.error.clone().unwrap_or_default())
                        })
                        .visible_when(move |r: &mut ReadCx<'_>| {
                            r.with(self.tools, |tools| tools.error.is_some())
                        }),
                    )
                    .child(match panel.tool {
                        Tool::Schedules => self.schedules(b),
                        Tool::Memory => self.memory(b),
                    }),
            )
            .into_view()
    }
}

pub fn complete_tool(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    id: u64,
    result: Result<SyscallReply, String>,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        let mut tools = w.get(shell.tools);
        if let Some(lookup) = tools.composer_lookup.filter(|lookup| lookup.id == id) {
            let scope = lookup.scope;
            tools.composer_lookup = None;
            if let Ok(SyscallReply::Memory(MemoryReply::Notes(notes))) = result
                && w.with(shell.security, Option::is_none)
                && w.with(shell.snapshot, |snapshot| scope.is_current(snapshot, shell.host()))
            {
                tools.composer_memory = Some((
                    scope,
                    notes.into_iter().filter(|note| {
                        note.archived_at_ms.is_none()
                            && !matches!(note.scope, MemoryScope::Workspace(other) if other != scope.workspace)
                    }).collect(),
                ));
            }
            w.set_if_changed(shell.tools, tools);
            return;
        }
        let Some(call) = tools.pending.take().filter(|call| call.id == id) else {
            return;
        };
        tools.queued = false;
        tools.error = match (call.request, result) {
            (Request::Schedule(request), Ok(SyscallReply::Schedule(reply))) => {
                tools.schedule.update(Some(request), reply);
                None
            }
            (Request::CreateSchedule(_), Ok(SyscallReply::Schedule(reply))) => {
                tools.schedule.update(None, reply);
                None
            }
            (Request::Memory(request), Ok(SyscallReply::Memory(reply))) => {
                tools.memory.update(request, reply);
                None
            }
            (_, Err(error)) => Some(error),
            _ => Some("The daemon returned an unexpected reply.".into()),
        };
        w.set_if_changed(shell.tools, tools);
    })
}

pub fn publish_schedules(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    rows: Vec<ScheduleView>,
    now_ms: u64,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        let mut tools = w.get(shell.tools);
        tools.schedule.replace(rows, now_ms);
        w.set_if_changed(shell.tools, tools);
    })
}

pub fn disconnect_tools(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        let mut tools = w.get(shell.tools);
        tools.schedule.disconnect();
        tools.composer_lookup = None;
        tools.composer_memory = None;
        tools.queued = false;
        if tools.pending.take().is_some() {
            tools.error = Some("The daemon connection closed.".into());
        }
        w.set_if_changed(shell.tools, tools);
    })
}
