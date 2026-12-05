//! Native presentation of the daemon's Session and Proc projection.

use std::{cell::Cell, rc::Rc};

use octara::prelude::*;
use octara_kit::{ControlSize, DialogState, alert_dialog, button, list, list_item};
use octoii_client::{
    projection::PendingState,
    ui_os::{RecordedFile, WorkbenchSnapshot},
};
use octoii_core::proc_kernel::{
    AccessMode, DriverKind, ProcInstance, ProcKind, ProcRecord, ProcState, SessionId,
};

use crate::approval::{APPROVAL_STATES, approval_label};
use crate::entry_view::EntryView;
use crate::stage::{DisplayMount, StageView};

#[derive(Clone, Default)]
pub(crate) struct WorkbenchMount(Rc<Cell<Option<(WindowId, Workbench)>>>);

impl WorkbenchMount {
    pub(crate) fn get(&self, window: WindowId) -> Option<Workbench> {
        self.0
            .get()
            .filter(|(mounted, _)| *mounted == window)
            .map(|(_, workbench)| workbench)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Workbench {
    snapshot: Signal<WorkbenchSnapshot>,
    session: Signal<Option<SessionId>>,
    process: Signal<Option<ProcInstance>>,
    entry_view: EntryView,
    report: Signal<Report>,
    security: Signal<Option<HostSecuritySurface>>,
}

#[derive(Clone, Default, PartialEq, Eq)]
enum Report {
    #[default]
    Idle,
    Queued {
        session: SessionId,
        target: String,
    },
    Opening,
    Failed(String),
}

impl Report {
    fn pending(&self) -> bool {
        matches!(self, Self::Queued { .. } | Self::Opening)
    }
}

pub(crate) fn mount(b: &mut BuildCx<'_>, mount: WorkbenchMount) -> Workbench {
    let snapshot = b.signal(WorkbenchSnapshot::default());
    let session = b.signal(None);
    let process = b.signal(None);
    let workbench = Workbench {
        snapshot,
        session,
        process,
        entry_view: EntryView::new(b, snapshot, session, process),
        report: b.signal(Report::Idle),
        security: b.signal(None),
    };
    let window = b.window();
    mount.0.set(Some((window, workbench)));
    b.on_cleanup(move |_| {
        if mount
            .get(window)
            .is_some_and(|active| active.snapshot == workbench.snapshot)
        {
            mount.0.set(None);
        }
    });
    workbench
}

/// Returns the Workbench selection for the background volume reader.
pub fn selected_session(
    display: &DisplayMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<SessionId>, AppError> {
    match display.workbench.get(window) {
        Some(workbench) => app.update_window(window, |w| w.get(workbench.session)),
        None => Ok(None),
    }
}

pub fn selected_entries(
    display: &DisplayMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<(ProcInstance, Option<u64>)>, AppError> {
    let Some(workbench) = display.workbench.get(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        let instance = w.get(workbench.process)?;
        w.with(workbench.snapshot, |snapshot| {
            let proc = snapshot
                .processes
                .iter()
                .find(|row| row.instance() == instance)?;
            if !proc.driver.has_entries() {
                return None;
            }
            let after = snapshot
                .proc_entries
                .get(&instance)
                .and_then(|tail| tail.entries.last())
                .map(|(seq, _)| *seq);
            Some((instance, after))
        })
    })
}

/// Applies a verified volume snapshot without requesting window or keyboard focus.
pub fn update(
    display: &DisplayMount,
    app: &mut App,
    window: WindowId,
    snapshot: WorkbenchSnapshot,
) -> Result<(), AppError> {
    let Some(workbench) = display.workbench.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        let (session, process) = selection(
            &snapshot,
            w.get(workbench.session),
            w.get(workbench.process),
        );
        w.set_if_changed(workbench.snapshot, snapshot);
        w.set_if_changed(workbench.session, session);
        w.set_if_changed(workbench.process, process);
        workbench.entry_view.sync_selection(w);
    })
}

fn selection(
    snapshot: &WorkbenchSnapshot,
    session: Option<SessionId>,
    process: Option<ProcInstance>,
) -> (Option<SessionId>, Option<ProcInstance>) {
    let session = session
        .filter(|id| snapshot.sessions.iter().any(|row| row.id == *id))
        .or_else(|| snapshot.sessions.first().map(|row| row.id));
    let mut processes = snapshot
        .processes
        .iter()
        .filter(|row| Some(row.session_id) == session);
    let selected = processes
        .clone()
        .find(|row| Some(row.instance()) == process)
        .or_else(|| processes.next());
    (session, selected.map(ProcRecord::instance))
}

/// Takes the pending recorded Diff request for the authenticated display host.
pub fn take_open_diff(
    display: &DisplayMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<(SessionId, RecordedFile)>, AppError> {
    let Some(workbench) = display.workbench.get(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| workbench.entry_view.take_open_diff(w))
}

/// Takes the pending report request for transmission by the authenticated display host.
pub fn take_open_report(
    display: &DisplayMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<(SessionId, String)>, AppError> {
    let Some(workbench) = display.workbench.get(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        if let Report::Queued { session, target } = w.get(workbench.report) {
            w.set(workbench.report, Report::Opening);
            Some((session, target))
        } else {
            None
        }
    })
}

/// Records the host's result and clears the busy state.
pub fn complete_open_report(
    display: &DisplayMount,
    app: &mut App,
    window: WindowId,
    result: Result<(), String>,
) -> Result<(), AppError> {
    let Some(workbench) = display.workbench.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        if w.get(workbench.report) == Report::Opening {
            w.set(
                workbench.report,
                result.map_or_else(Report::Failed, |()| Report::Idle),
            );
        }
    })
}

impl Workbench {
    pub(crate) fn has_security_surface(self, w: &mut WriteCx<'_>) -> bool {
        w.with(self.security, Option::is_some)
    }

    pub(crate) fn select_block(self, w: &mut WriteCx<'_>, pane: &octoii_client::ui_os::PaneRef) {
        w.set_if_changed(self.session, Some(pane.block.session_id));
        w.set_if_changed(self.process, Some(pane.owner));
        self.entry_view.sync_selection(w);
    }

    pub(crate) fn agent_block(
        self,
        b: &mut BuildCx<'_>,
        pane: &octoii_client::ui_os::PaneRef,
    ) -> El {
        self.entry_view
            .explicit_block(b, pane.block.session_id, pane.owner)
    }
    pub(crate) fn view(self, b: &mut BuildCx<'_>, stage: StageView) -> El {
        let compact = b.env().size_class;
        let sidebar = self.sessions(b);
        let main = self.inspector(b);
        let panes = self.entry_view.layout(b, compact, main);
        vstack()
            .test_id("workbench")
            .fill()
            .min_width(0)
            .min_height(0)
            .background(ColorToken::Canvas)
            .child(
                hstack()
                    .padding(spacing_steps(4.0))
                    .spacing(spacing_steps(3.0))
                    .align(Align::Center)
                    .child(text("Workbench").font(Font::Headline).level(1))
                    .child(spacer())
                    .child(
                        button("Stage")
                            .test_id("workbench-stage")
                            .control_size(ControlSize::Small)
                            .on_tap(move |w| stage.open(w)),
                    ),
            )
            .child(divider())
            .child(
                hstack()
                    .expand()
                    .style_with(move |r, style| {
                        if r.get(compact) == SizeClass::Compact {
                            style.direction(FlexDirection::Column)
                        } else {
                            style
                        }
                    })
                    .child(sidebar.style_with(move |r, style| {
                        if r.get(compact) == SizeClass::Compact {
                            style.fill_width().max_height(fraction(0.3))
                        } else {
                            style.width(240).fill_height()
                        }
                    }))
                    .child(panes),
            )
    }

    fn sessions(self, b: &mut BuildCx<'_>) -> El {
        let sessions = b.derive_list(move |r| {
            r.with(self.snapshot, |snapshot| {
                snapshot
                    .sessions
                    .iter()
                    .map(|session| (session.id, session.title.clone()))
                    .collect::<Vec<_>>()
            })
        });
        list()
            .header(
                text("Sessions")
                    .font(Font::Subheadline)
                    .font_weight(Weight::Semibold),
            )
            .label("Sessions")
            .test_id("workbench-sessions")
            .padding(spacing_steps(3.0))
            .background(ColorToken::Surface)
            .scroll(Axis::Vertical)
            .shrink(0.0)
            .empty(bind(move |r: &mut ReadCx<'_>| r.keys(sessions).is_empty()))
            .empty_view(
                text(move |r: &mut ReadCx<'_>| {
                    if r.with(self.snapshot, |snapshot| snapshot.unavailable) {
                        "Workspace data unavailable"
                    } else {
                        "No sessions yet"
                    }
                })
                .font(Font::Caption),
            )
            .child(each(sessions, move |b, &session, title| {
                list_item(
                    text(move |r: &mut ReadCx<'_>| r.try_get(title).unwrap_or_default()).truncate(),
                )
                .test_id(format!("workbench-session-{session}"))
                .selected(bind(move |r: &mut ReadCx<'_>| {
                    r.get(self.session) == Some(session)
                }))
                .on_tap(move |w| {
                    if w.get(self.session) == Some(session) {
                        return;
                    }
                    let first = w.with(self.snapshot, |snapshot| {
                        snapshot
                            .processes
                            .iter()
                            .find(|row| row.session_id == session)
                            .map(ProcRecord::instance)
                    });
                    w.set_if_changed(self.session, Some(session));
                    w.set_if_changed(self.process, first);
                    self.entry_view.sync_selection(w);
                })
                .build(b)
            }))
            .build(b)
    }

    fn inspector(self, b: &mut BuildCx<'_>) -> El {
        let title = b.memo(move |r| {
            let selected = r.get(self.session);
            r.with(self.snapshot, |data| {
                data.sessions
                    .iter()
                    .find(|session| Some(session.id) == selected)
                    .map_or_else(|| "Processes".to_owned(), |session| session.title.clone())
            })
        });
        let rows = b.derive_list(move |r| {
            let selected = r.get(self.session);
            r.with(self.snapshot, |data| {
                data.processes
                    .iter()
                    .filter(|process| Some(process.session_id) == selected)
                    .cloned()
                    .map(|row| (format!("{}-{}", row.id, row.instance_gen), row))
                    .collect::<Vec<_>>()
            })
        });
        let approvals = b.memo(move |r| {
            let selected = r.get(self.session);
            r.with(self.snapshot, |snapshot| {
                let states = selected.and_then(|id| snapshot.pending.get(&id))?;
                approval_summary(states)
            })
        });
        let list = list()
            .label("Processes")
            .test_id("workbench-processes")
            .empty(bind(move |r: &mut ReadCx<'_>| r.keys(rows).is_empty()))
            .empty_view(text("No processes in this session").font(Font::Subheadline))
            .child(each(rows, move |b, _, row| {
                // Rows follow the daemon's exact instance identity, not a display alias.
                let record = b.read(|r| r.get(row));
                let instance = record.instance();
                let label = text(move |r: &mut ReadCx<'_>| {
                    r.try_with(row, process_name).unwrap_or_default()
                })
                .truncate();
                let status = text(move |r: &mut ReadCx<'_>| {
                    r.try_with(row, |row| process_status(&row.state))
                        .unwrap_or_default()
                })
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary)
                .shrink(0.0);
                list_item(
                    hstack()
                        .fill_width()
                        .align(Align::Center)
                        .child(label)
                        .child(spacer())
                        .child(status),
                )
                .test_id(format!(
                    "workbench-process-{}-{}",
                    instance.proc_id, instance.instance_gen
                ))
                .selected(bind(move |r: &mut ReadCx<'_>| {
                    r.get(self.process) == Some(instance)
                }))
                .on_tap(move |w| {
                    w.set_if_changed(self.process, Some(instance));
                    self.entry_view.sync_selection(w);
                })
                .build(b)
            }))
            .build(b);

        vstack()
            .test_id("workbench-inspector")
            .expand()
            .min_width(0)
            .min_height(0)
            .scroll(Axis::Vertical)
            .padding(spacing_steps(5.0))
            .spacing(spacing_steps(4.0))
            .child(
                text(title)
                    .font(Font::Title3)
                    .level(2)
                    .truncate()
                    .test_id("workbench-session-title"),
            )
            .child(list)
            .child(show(
                move |r| r.with(approvals, Option::is_some),
                move |_| {
                    text(move |r: &mut ReadCx<'_>| r.get(approvals).unwrap_or_default())
                        .test_id("workbench-inbox-status")
                        .font(Font::Caption)
                },
            ))
            .child(self.process_detail(b))
            .child(self.entry_view.main_pane())
    }

    fn process_detail(self, b: &mut BuildCx<'_>) -> View {
        let process = b.memo(move |r| {
            let selected = r.get(self.process);
            r.with(self.snapshot, |snapshot| {
                snapshot
                    .processes
                    .iter()
                    .find(|row| Some(row.instance()) == selected)
                    .cloned()
            })
        });
        show(
            move |r| r.with(process, Option::is_some),
            move |_| {
                vstack()
                    .test_id("workbench-process-detail")
                    .spacing(spacing_steps(3.0))
                    .child(divider())
                    .child(
                        hstack()
                            .align(Align::Center)
                            .spacing(spacing_steps(2.0))
                            .child(
                                text(move |r: &mut ReadCx<'_>| {
                                    r.with(process, |selected| {
                                        selected.as_ref().map(process_name).unwrap_or_default()
                                    })
                                })
                                .test_id("workbench-process-name")
                                .font(Font::Headline)
                                .truncate(),
                            )
                            .child(spacer())
                            .child(
                                button("Open report")
                                    .control_size(ControlSize::Small)
                                    .test_id("workbench-open-report")
                                    .disabled(bind(move |r: &mut ReadCx<'_>| {
                                        r.with(self.report, Report::pending)
                                    }))
                                    .on_tap(move |w| {
                                        if w.with(self.report, Report::pending) {
                                            return;
                                        }
                                        if let Some(row) = w.get(process) {
                                            w.set(
                                                self.report,
                                                Report::Queued {
                                                    session: row.session_id,
                                                    target: row.id.to_string(),
                                                },
                                            );
                                        }
                                    }),
                            ),
                    )
                    .child(
                        text(move |r: &mut ReadCx<'_>| {
                            r.with(process, |selected| {
                                selected.as_ref().map(process_details).unwrap_or_default()
                            })
                        })
                        .font(Font::Subheadline)
                        .foreground(ColorToken::LabelSecondary),
                    )
                    .child(
                        text(move |r: &mut ReadCx<'_>| {
                            r.with(process, |selected| {
                                selected
                                    .as_ref()
                                    .map(|row| row.cwd_hint.clone())
                                    .unwrap_or_default()
                            })
                        })
                        .visible_when(move |r: &mut ReadCx<'_>| {
                            r.with(process, |selected| {
                                selected
                                    .as_ref()
                                    .is_some_and(|row| !row.cwd_hint.is_empty())
                            })
                        })
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelTertiary)
                        .truncate(),
                    )
                    .child(show(
                        move |r| r.with(self.report, |state| matches!(state, Report::Failed(_))),
                        move |_| {
                            text(move |r: &mut ReadCx<'_>| {
                                r.with(self.report, |state| {
                                    if let Report::Failed(message) = state {
                                        message.clone()
                                    } else {
                                        String::new()
                                    }
                                })
                            })
                            .test_id("workbench-report-error")
                            .font(Font::Subheadline)
                            .foreground(ColorToken::Danger)
                        },
                    ))
            },
        )
    }

    pub(crate) fn security_surface(self, b: &mut BuildCx<'_>) -> View {
        let open = b.binding(
            move |r| r.with(self.security, Option::is_some),
            move |w, open| {
                if !open {
                    w.set_if_changed(self.security, None);
                }
            },
        );
        let state = DialogState::new(b, open);
        alert_dialog(state)
            .test_id("host-security-surface")
            .title("Security")
            .content(move |_| {
                keyed(
                    move |r| SecurityContent(r.get(self.security)),
                    move |b, content| {
                        content
                            .0
                            .as_ref()
                            .map(|surface| (surface.render)(b))
                            .unwrap_or_else(|| hstack().into_view())
                    },
                )
            })
            .build()
            .sensitive()
            .into_view()
    }
}

pub(crate) fn process_name(process: &ProcRecord) -> String {
    match &process.alias {
        Some(alias) if !alias.is_empty() => format!("{alias} · {}", process.display_ref),
        _ => process.display_ref.clone(),
    }
}

pub(crate) fn process_status(state: &ProcState) -> &'static str {
    match state {
        ProcState::Starting => "Starting",
        ProcState::Running => "Running",
        ProcState::Blocked { .. } => "Blocked",
        ProcState::NeedsHandoff { .. } => "Needs handoff",
        ProcState::Idle => "Idle",
        ProcState::Exited { .. } => "Exited",
        ProcState::Failed { .. } => "Failed",
        ProcState::Lost => "Lost",
        ProcState::Unknown => "Unknown",
    }
}

fn approval_summary(states: &[PendingState]) -> Option<String> {
    let labels: Vec<_> = APPROVAL_STATES
        .into_iter()
        .filter_map(|state| {
            let count = states.iter().filter(|&&observed| observed == state).count();
            (count > 0).then(|| format!("{} ({count})", approval_label(state)))
        })
        .collect();
    (!labels.is_empty()).then(|| labels.join(" · "))
}

fn process_details(process: &ProcRecord) -> String {
    let kind = match process.kind {
        ProcKind::Agent => "Agent",
        ProcKind::Command => "Command",
    };
    let driver = match &process.driver {
        DriverKind::Pty { .. } => "Terminal",
        DriverKind::Acp { .. } => "ACP",
        DriverKind::Direct { .. } => "Direct",
        DriverKind::Builtin => "Built-in",
        DriverKind::RemoteCommand => "Remote command",
    };
    let access = match process.access_mode {
        AccessMode::ReadOnly => "Read-only",
        AccessMode::Ask => "Ask",
        AccessMode::Auto => "Auto",
        AccessMode::Full => "Full access",
    };
    format!(
        "{kind} · {driver} · {access} · {}",
        process_status(&process.state)
    )
}

/// Local-only UI supplied by the trusted host for a security interaction.
///
/// The host owns the request's lifecycle and result. This type has no wire representation.
#[derive(Clone)]
pub struct HostSecuritySurface {
    render: Rc<dyn Fn(&mut BuildCx<'_>) -> View>,
}

impl HostSecuritySurface {
    pub fn new<V: IntoView>(render: impl Fn(&mut BuildCx<'_>) -> V + 'static) -> Self {
        Self {
            render: Rc::new(move |b| render(b).into_view()),
        }
    }
}

impl PartialEq for HostSecuritySurface {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.render, &other.render)
    }
}

#[derive(PartialEq)]
struct SecurityContent(Option<HostSecuritySurface>);

impl std::fmt::Display for SecurityContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("security")
    }
}

/// Mounts or dismisses a security dialog via the trusted in-process host.
pub fn mount_security_surface(
    display: &DisplayMount,
    app: &mut App,
    window: WindowId,
    surface: Option<HostSecuritySurface>,
) -> Result<(), AppError> {
    let Some(workbench) = display.workbench.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        w.set_if_changed(workbench.security, surface);
    })
}

/// Whether a capture must be refused because security UI is active or the mount is absent.
pub fn security_active(
    display: &DisplayMount,
    app: &mut App,
    window: WindowId,
) -> Result<bool, AppError> {
    let Some(workbench) = display.workbench.get(window) else {
        return Ok(true);
    };
    app.update_window(window, |w| w.with(workbench.security, Option::is_some))
}

#[cfg(test)]
mod tests {
    use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};
    use octoii_client::projection::ProcEntries;
    use octoii_core::proc_kernel::{
        AccountSource, ArtifactLink, BlockId, BlockRef, DiffLine, DiffLineKind, EntryBody, EntryId,
        EntryKey, ExecState, Exploration, FileEdit, HostId, InteractionKind, InteractionPrompt,
        MessageRole, NoticeKind, PlanStep, ProcAction, ProcEntry, ProcId, RunId, SessionRecord,
        StatusEntry, WorkMode, WorkspaceId,
    };
    use std::sync::Arc;

    use super::*;

    fn snapshot() -> WorkbenchSnapshot {
        let sessions: Vec<_> = [(1, "Build"), (2, "Review")]
            .into_iter()
            .map(|(id, title)| SessionRecord {
                id: SessionId([id; 16]),
                title: title.into(),
                workspace: WorkspaceId([9; 16]),
                created_ms: u64::from(id),
            })
            .collect();
        let processes = sessions
            .iter()
            .enumerate()
            .map(|(index, session)| ProcRecord {
                id: ProcId([index as u8 + 1; 16]),
                instance_gen: 4,
                display_ref: format!("p{}", index + 1),
                alias: None,
                session_id: session.id,
                kind: ProcKind::Command,
                spawned_by: None,
                host: HostId([0; 32]),
                driver: DriverKind::default(),
                account_source: AccountSource::default(),
                access_mode: AccessMode::ReadOnly,
                work_mode: WorkMode::Execute,
                state: ProcState::Running,
                cwd_hint: String::new(),
                created_ms: session.created_ms,
                exited_ms: None,
            })
            .collect();
        WorkbenchSnapshot {
            sessions,
            processes,
            ..WorkbenchSnapshot::default()
        }
    }

    fn action(driver: &mut HeadlessDriver, window: WindowId, id: &str, action: AgentAction) {
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [node] = tree.test_ids(id) else {
            panic!("expected one node with test ID {id}");
        };
        let target = tree.guard(*node);
        let receipt = driver.execute(AgentRequest::new(
            Some(window),
            AgentCommand::Act { target, action },
        ));
        assert!(receipt.ok, "{receipt:?}");
    }

    fn text_at(driver: &HeadlessDriver, window: WindowId, id: &str) -> String {
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [node] = tree.test_ids(id) else {
            panic!("expected one node with test ID {id}");
        };
        tree.text(*node).unwrap().text.to_string()
    }

    fn visible_text(driver: &HeadlessDriver, window: WindowId) -> String {
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let mut nodes = vec![tree.root()];
        let mut text = String::new();
        while let Some(node) = nodes.pop() {
            nodes.extend(tree.children(node).iter().rev().copied());
            if let Some(label) = tree.text(node) {
                text.push_str(&label.text);
                text.push('\n');
            }
        }
        text
    }

    fn tail(proc: &ProcRecord, entries: impl IntoIterator<Item = EntryBody>) -> Arc<ProcEntries> {
        Arc::new(ProcEntries {
            instance: proc.instance(),
            cold_gap: None,
            has_older_items: false,
            provisional: Vec::new(),
            entries: entries
                .into_iter()
                .enumerate()
                .map(|(index, body)| {
                    (
                        index as u64 + 1,
                        ProcEntry {
                            key: EntryKey {
                                run_id: RunId("run/1".into()),
                                entry_id: EntryId(index.to_string()),
                            },
                            dispatch_id: None,
                            revision: 1,
                            body,
                        },
                    )
                })
                .collect(),
        })
    }

    #[test]
    fn agent_renders_typed_entries_and_retains_exploration_and_reasoning_folds() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        let mut snapshot = snapshot();
        let proc = &mut snapshot.processes[0];
        proc.driver = DriverKind::Builtin;
        let selected = proc.instance();
        snapshot.agent_sessions.insert(proc.session_id);
        let explore = |operation| {
            EntryBody::Action(ProcAction::Explore {
                operations: vec![operation],
                state: ExecState::Completed,
            })
        };
        snapshot.proc_entries.insert(
            selected,
            tail(
                proc,
                [
                    explore(Exploration::Read {
                        path: "src/only_when_expanded.rs".into(),
                    }),
                    explore(Exploration::Search {
                        query: Some("ready-check".into()),
                        label: None,
                    }),
                    EntryBody::Message {
                        role: MessageRole::Assistant,
                        markdown: "**Built the widget**".into(),
                    },
                    explore(Exploration::Read {
                        path: "src/later.rs".into(),
                    }),
                    EntryBody::Reasoning {
                        summary: Some("Check conditions\nAdditional line".into()),
                        detail: "Detailed reasoning".into(),
                    },
                    EntryBody::Action(ProcAction::Command {
                        label: "Run checks".into(),
                        command: Some("cargo test".into()),
                        state: ExecState::Failed,
                        exit_code: Some(7),
                    }),
                    EntryBody::Action(ProcAction::ToolCall {
                        name: "Inspect".into(),
                        state: ExecState::Running,
                        summary: Some("Indexing items".into()),
                    }),
                    EntryBody::Plan(vec![PlanStep {
                        label: "Verify widget".into(),
                        state: ExecState::Completed,
                    }]),
                    EntryBody::Interaction(InteractionPrompt {
                        request_id: "private-id".into(),
                        kind: InteractionKind::SecretRequest,
                        summary: "private-payload".into(),
                    }),
                    EntryBody::Artifact(ArtifactLink {
                        block: BlockRef {
                            session_id: proc.session_id,
                            id: BlockId([6; 16]),
                        },
                        title: "Build report".into(),
                    }),
                    EntryBody::Status(StatusEntry::Notice {
                        kind: NoticeKind::Quota,
                        summary: "Usage limit".into(),
                    }),
                ],
            ),
        );
        update(&display, driver.app_mut(), window, snapshot.clone()).unwrap();
        let content = visible_text(&driver, window);
        for expected in [
            "Exploration · 2 steps",
            "Exploration · 1 step",
            "Built the widget",
            "Reasoning · Check conditions",
            "Exit code 7",
            "Indexing items",
            "Plan · 1 of 1 complete",
            "Verify widget",
            "Complete this request on the host",
            "Build report",
            "Usage limit",
        ] {
            assert!(
                content.contains(expected),
                "missing {expected:?} in {content}"
            );
        }
        for hidden in [
            "only_when_expanded",
            "Detailed reasoning",
            "Additional line",
            "private-id",
            "private-payload",
            "**Built the widget**",
        ] {
            assert!(
                !content.contains(hidden),
                "unexpected {hidden:?} in {content}"
            );
        }
        action(
            &mut driver,
            window,
            "entry-reasoning-trigger",
            AgentAction::Focus,
        );
        action(
            &mut driver,
            window,
            "entry-reasoning-trigger",
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let focus = tree.focus();
        let explore = tree.guard(tree.test_ids("entry-exploration-trigger")[0]);
        let receipt = driver.execute(AgentRequest::new(
            Some(window),
            AgentCommand::Act {
                target: explore,
                action: AgentAction::Semantic {
                    action: SemanticAction::Activate,
                },
            },
        ));
        assert!(receipt.ok, "{receipt:?}");
        let content = visible_text(&driver, window);
        assert!(content.contains("src/only_when_expanded.rs"));
        assert!(content.contains("ready-check"));
        assert!(!content.contains("src/later.rs"));

        let old = &snapshot.proc_entries[&selected];
        let mut entries = old.entries.clone();
        entries[4].1.revision += 1;
        entries[4].1.body = EntryBody::Reasoning {
            summary: Some("Checked conditions".into()),
            detail: "Updated reasoning".into(),
        };
        snapshot.proc_entries.insert(
            selected,
            Arc::new(ProcEntries {
                instance: selected,
                entries,
                provisional: Vec::new(),
                cold_gap: None,
                has_older_items: false,
            }),
        );
        update(&display, driver.app_mut(), window, snapshot).unwrap();
        let content = visible_text(&driver, window);
        assert!(content.contains("Updated reasoning"));
        assert!(content.contains("src/only_when_expanded.rs"));
        assert!(focus.is_some());
        assert_eq!(
            driver
                .app()
                .runtime()
                .window(window)
                .unwrap()
                .tree()
                .focus(),
            focus
        );
    }

    #[test]
    fn agent_peek_promotes_a_verified_child_and_file_edit_shows_recorded_diff() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        let mut snapshot = snapshot();
        let mut parent = snapshot.processes[0].clone();
        parent.driver = DriverKind::Builtin;
        snapshot.processes[0] = parent.clone();
        let mut child = parent.clone();
        child.id = ProcId([3; 16]);
        child.spawned_by = Some(parent.id);
        child.display_ref = "p3".into();
        snapshot.processes.push(child.clone());
        snapshot.agent_sessions.insert(parent.session_id);
        snapshot.proc_entries.insert(
            parent.instance(),
            tail(
                &parent,
                [
                    EntryBody::Action(ProcAction::FileEdit {
                        files: vec![FileEdit {
                            path: "src/main.rs".into(),
                            previous_path: None,
                            diff: None,
                            patch: None,
                            lines: vec![DiffLine {
                                kind: DiffLineKind::Added,
                                line: 19,
                                text: "let ready = true;".into(),
                            }],
                        }],
                        state: ExecState::Completed,
                        unified_patch: None,
                    }),
                    EntryBody::Status(StatusEntry::SubProc {
                        instance: child.instance(),
                        label: "Review widget".into(),
                    }),
                ],
            ),
        );
        snapshot.proc_entries.insert(
            child.instance(),
            tail(
                &child,
                [EntryBody::Message {
                    role: MessageRole::Assistant,
                    markdown: "Reviewing the widget".into(),
                }],
            ),
        );
        update(&display, driver.app_mut(), window, snapshot.clone()).unwrap();
        action(
            &mut driver,
            window,
            "entry-open-diff",
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        assert!(visible_text(&driver, window).contains("19 + let ready = true;"));
        action(
            &mut driver,
            window,
            "entry-close-pane",
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        assert!(!visible_text(&driver, window).contains("let ready = true"));

        action(
            &mut driver,
            window,
            "entry-subproc-peek",
            AgentAction::Focus,
        );
        action(
            &mut driver,
            window,
            "entry-subproc-peek",
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        assert!(visible_text(&driver, window).contains("Reviewing the widget"));
        action(
            &mut driver,
            window,
            "entry-promote-peek",
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert_eq!(tree.test_ids("entry-secondary-pane").len(), 1);
        assert_eq!(tree.test_ids("entry-splitter").len(), 1);
        assert!(tree.test_ids("entry-subproc-peek-popover").is_empty());
        assert_eq!(
            tree.focus(),
            tree.test_ids("entry-subproc-peek").first().copied()
        );
        assert_eq!(text_at(&driver, window, "workbench-process-name"), "p1");
        assert!(visible_text(&driver, window).contains("Reviewing the widget"));

        let pane_width = |driver: &HeadlessDriver| {
            let window = driver.app().runtime().window(window).unwrap();
            let [pane] = window.tree().test_ids("entry-secondary-pane") else {
                panic!("expected the promoted pane");
            };
            window.geometry(*pane).unwrap().rect.w
        };
        let before = pane_width(&driver);
        action(&mut driver, window, "entry-splitter", AgentAction::Focus);
        let receipt = driver
            .dispatch(
                window,
                octara::Input::Interaction(octara::model::input::InteractionEvent::Key(
                    KeyEvent::new(Key::Left, Modifiers::empty()),
                )),
            )
            .unwrap();
        assert!(receipt.handled);
        assert!(pane_width(&driver) > before);

        // A new instance with the same ProcId cannot inherit a stale Peek or split.
        snapshot.processes[2].instance_gen += 1;
        update(&display, driver.app_mut(), window, snapshot).unwrap();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(tree.test_ids("entry-secondary-pane").is_empty());
        assert!(tree.test_ids("entry-subproc-peek").is_empty());
        assert!(!visible_text(&driver, window).contains("Reviewing the widget"));
    }

    #[test]
    fn diff_citation_keeps_the_selected_record_after_switching_sessions() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        let mut snapshot = snapshot();
        let proc = &mut snapshot.processes[0];
        proc.driver = DriverKind::Builtin;
        let source = proc.session_id;
        let owner = proc.id;
        let path = "src/./New Name.rs";
        let seq = 87;
        let mut entry_view = tail(
            proc,
            [EntryBody::Action(ProcAction::FileEdit {
                files: vec![FileEdit {
                    path: path.into(),
                    previous_path: Some("src/old_name.rs".into()),
                    diff: None,
                    patch: None,
                    lines: vec![DiffLine {
                        kind: DiffLineKind::Added,
                        line: 3,
                        text: "fn renamed() {}".into(),
                    }],
                }],
                state: ExecState::Completed,
                unified_patch: None,
            })],
        );
        Arc::get_mut(&mut entry_view).unwrap().entries[0].0 = seq;
        snapshot.agent_sessions.insert(source);
        snapshot.proc_entries.insert(proc.instance(), entry_view);
        let other_session = snapshot.sessions[1].id;
        update(&display, driver.app_mut(), window, snapshot).unwrap();

        action(
            &mut driver,
            window,
            "entry-open-diff",
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        assert_eq!(
            take_open_diff(&display, driver.app_mut(), window).unwrap(),
            None
        );
        action(
            &mut driver,
            window,
            "entry-cite-diff",
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        action(
            &mut driver,
            window,
            &format!("workbench-session-{other_session}"),
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        assert_eq!(
            selected_session(&display, driver.app_mut(), window).unwrap(),
            Some(other_session),
        );
        assert_eq!(
            take_open_diff(&display, driver.app_mut(), window).unwrap(),
            Some((
                source,
                RecordedFile {
                    proc: owner,
                    seq,
                    path: path.into()
                }
            )),
        );
        assert_eq!(
            take_open_diff(&display, driver.app_mut(), window).unwrap(),
            None
        );
    }

    #[test]
    fn report_uses_selected_session_and_proc_and_refresh_stays_passive() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let [window] = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[..]
        else {
            panic!("expected one Workbench window");
        };
        let snapshot = snapshot();
        update(&display, driver.app_mut(), window, snapshot.clone()).unwrap();
        let selected = &snapshot.processes[1];
        let session_control = format!("workbench-session-{}", selected.session_id);
        action(
            &mut driver,
            window,
            &session_control,
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        assert_eq!(
            text_at(&driver, window, "workbench-session-title"),
            "Review"
        );
        assert_eq!(text_at(&driver, window, "workbench-process-name"), "p2");
        action(&mut driver, window, &session_control, AgentAction::Focus);
        let focus = driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .tree()
            .focus();

        let mut refreshed = snapshot.clone();
        refreshed.processes[1].state = ProcState::Idle;
        refreshed.pending.insert(
            selected.session_id,
            vec![PendingState::PendingHost, PendingState::Expired],
        );
        refreshed.sessions.reverse();
        update(&display, driver.app_mut(), window, refreshed).unwrap();
        assert_eq!(
            text_at(&driver, window, "workbench-session-title"),
            "Review"
        );
        assert!(focus.is_some());
        assert_eq!(
            text_at(&driver, window, "workbench-inbox-status"),
            "Pending host (1) · Expired (1)"
        );
        assert_eq!(
            driver
                .app()
                .runtime()
                .window(window)
                .unwrap()
                .tree()
                .focus(),
            focus
        );

        action(
            &mut driver,
            window,
            "workbench-open-report",
            AgentAction::Semantic {
                action: SemanticAction::Activate,
            },
        );
        assert_eq!(
            take_open_report(&display, driver.app_mut(), window).unwrap(),
            Some((selected.session_id, selected.id.to_string()))
        );
        assert_eq!(
            take_open_report(&display, driver.app_mut(), window).unwrap(),
            None
        );
        complete_open_report(
            &display,
            driver.app_mut(),
            window,
            Err("Report is unavailable".into()),
        )
        .unwrap();
        assert_eq!(
            text_at(&driver, window, "workbench-report-error"),
            "Report is unavailable"
        );
    }

    #[test]
    fn approval_summary_distinguishes_acceptance_from_execution() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        let mut snapshot = snapshot();
        let session = snapshot.sessions[0].id;
        for (state, label) in [
            (PendingState::PendingHost, "Pending host (1)"),
            (PendingState::Accepted, "Accepted (1)"),
            (PendingState::Executed, "Executed (1)"),
            (PendingState::Expired, "Expired (1)"),
            (PendingState::Rejected, "Rejected (1)"),
            (PendingState::Failed, "Failed (1)"),
            (PendingState::Unknown, "Unknown (1)"),
        ] {
            snapshot.pending.insert(session, vec![state]);
            update(&display, driver.app_mut(), window, snapshot.clone()).unwrap();
            assert_eq!(text_at(&driver, window, "workbench-inbox-status"), label);
        }
    }

    #[test]
    fn trusted_security_content_occupies_the_modal_and_requires_capture_refusal() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        assert!(!security_active(&display, driver.app_mut(), window).unwrap());
        mount_security_surface(
            &display,
            driver.app_mut(),
            window,
            Some(HostSecuritySurface::new(|_| {
                text("Host confirmation").test_id("test-security-content")
            })),
        )
        .unwrap();
        assert!(security_active(&display, driver.app_mut(), window).unwrap());
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(tree.front_modal().is_some());
        let [content] = tree.test_ids("test-security-content") else {
            panic!("expected the security content in the modal");
        };
        assert!(tree.is_semantically_sensitive(*content));
        assert_eq!(
            tree.text(*content).unwrap().text.as_ref(),
            "Host confirmation"
        );
        let receipt = driver.execute(AgentRequest::semantic(
            Some(window.into()),
            AgentCommand::Observe,
        ));
        assert!(receipt.ok && receipt.semantic.is_some(), "{receipt:?}");
        let wire = serde_json::to_string(&receipt).unwrap();
        assert!(!wire.contains("Host confirmation"));
        assert!(!wire.contains("test-security-content"));
        let inspection = driver.execute(AgentRequest::new(Some(window), AgentCommand::Observe));
        assert!(
            inspection.ok && inspection.snapshot.is_some(),
            "{inspection:?}"
        );
        assert!(
            !serde_json::to_string(&inspection)
                .unwrap()
                .contains("Host confirmation")
        );
        mount_security_surface(&display, driver.app_mut(), window, None).unwrap();
        assert!(!security_active(&display, driver.app_mut(), window).unwrap());
    }
}
