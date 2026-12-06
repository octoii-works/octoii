use super::*;
use octara_kit::ControlSize;
use octoii_core::{
    Syscall, SyscallReply,
    memory::{MemoryReply, MemoryRequest},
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
}

impl ToolCall {
    pub fn into_syscall(self, now_ms: u64) -> Syscall {
        match self.request {
            Request::Schedule(request) => Syscall::Schedule { request },
            Request::CreateSchedule(create) => Syscall::Schedule {
                request: create.request(now_ms),
            },
            Request::Memory(request) => Syscall::Memory { request },
        }
    }
}

impl Shell {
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
        if !tools.queued {
            return None;
        }
        tools.queued = false;
        let call = tools.pending.clone();
        w.set_if_changed(self.tools, tools);
        call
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
        let title = match panel.tool {
            Tool::Schedules => "Schedules",
            Tool::Memory => "Memory",
        };
        let header = hstack().child(text(title).grow(1.)).child(
            button(if panel.pinned {
                "Dismiss"
            } else {
                "Pin in split"
            })
            .test_id(if panel.pinned {
                "workspace-tool-dismiss"
            } else {
                "workspace-tool-pin"
            })
            .control_size(ControlSize::Small)
            .ghost()
            .on_tap(move |w| {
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
            }),
        );
        vstack()
            .fill()
            .min_height(0)
            .padding(spacing_steps(2.0))
            .spacing(spacing_steps(2.0))
            .child(header)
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
            })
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
        tools.queued = false;
        if tools.pending.take().is_some() {
            tools.error = Some("The daemon connection closed.".into());
        }
        w.set_if_changed(shell.tools, tools);
    })
}
