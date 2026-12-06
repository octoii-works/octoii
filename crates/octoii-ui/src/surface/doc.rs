//! Agent documents and embeddable document blocks.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    fmt,
    sync::Arc,
};

use octara::{
    prelude::*,
    runtime::graph::text_buf::TextEdit,
    view::{IntoText, Rich, Span},
};
use octara_kit::{ButtonVariant, ControlSize, OverlayExt, button, disclosure, text_field};
use octara_markdown::{Completion, MarkdownComposer, TriggerConfig};
use octoii_client::{
    projection::ProcEntries,
    rpc::{BlockPlacement, BlockTarget, MountedBlock, RecordedFile, WindowSnapshot},
};
use octoii_core::{
    BlockKind, BrowserEvidence, DiffLineKind, DirectProvider, DriverKind, EntryBody, EntryKey,
    ExecState, FileEdit, InspectOp, InteractionKind, MessageRole, NoticeKind, ProcAction,
    ProcInstance, ProcKind, ProcRecord, ProcState, SessionId, StatusEntry,
};

use super::directives::{self, ChoiceKey, ChoiceStatus};

use crate::{
    chrome::{self, Intent, Shell},
    model::RunMode,
};

#[derive(Clone, Copy)]
pub(crate) struct AgentDocument {
    snapshot: Signal<WindowSnapshot>,
    intent: Signal<Option<Intent>>,
    drafts: Signal<BTreeMap<ProcInstance, ComposerDraft>>,
    answered: Signal<BTreeMap<ChoiceKey, Vec<String>>>,
}

#[derive(Clone, Default, PartialEq)]
struct ComposerDraft {
    text: String,
    sending: Option<PendingSend>,
}

#[derive(Clone, PartialEq)]
enum PendingSend {
    Text,
    Choice {
        key: ChoiceKey,
        options: Vec<String>,
    },
}

#[derive(Clone, Copy)]
pub(super) struct Target {
    pub(super) session: SessionId,
    pub(super) instance: ProcInstance,
}

impl AgentDocument {
    pub(crate) fn new(
        b: &mut BuildCx<'_>,
        snapshot: Signal<WindowSnapshot>,
        intent: Signal<Option<Intent>>,
    ) -> Self {
        Self {
            snapshot,
            intent,
            drafts: b.signal(BTreeMap::new()),
            answered: b.signal(BTreeMap::new()),
        }
    }

    pub(crate) fn complete_send(self, w: &mut WriteCx<'_>, instance: ProcInstance, success: bool) {
        let mut drafts = w.get(self.drafts);
        let Some(draft) = drafts.get_mut(&instance) else {
            return;
        };
        let Some(pending) = draft.sending.take() else {
            return;
        };
        if success {
            match pending {
                PendingSend::Text => draft.text.clear(),
                PendingSend::Choice { key, options } => {
                    let mut answered = w.get(self.answered);
                    answered.insert(key, options);
                    w.set(self.answered, answered);
                }
            }
        }
        if draft.text.is_empty() {
            drafts.remove(&instance);
        }
        w.set(self.drafts, drafts);
    }

    fn send_ready(self, r: &mut ReadCx<'_>, target: Target, shell: Shell) -> bool {
        r.with(self.snapshot, |snapshot| {
            !snapshot.unavailable
                && record(snapshot, target).is_some_and(|proc| proc.state.accepts_input())
        }) && r.with(shell.security, Option::is_none)
            && !r.with(self.drafts, |drafts| {
                drafts
                    .get(&target.instance)
                    .is_some_and(|d| d.sending.is_some())
            })
    }

    fn send(
        self,
        w: &mut WriteCx<'_>,
        target: Target,
        shell: Shell,
        text: String,
        pending: PendingSend,
    ) -> bool {
        if text.trim().is_empty()
            || !w.read(|r| self.send_ready(r, target, shell))
            || !shell.post(
                w,
                Intent::Send {
                    instance: target.instance,
                    text,
                },
            )
        {
            return false;
        }
        let mut drafts = w.get(self.drafts);
        drafts.entry(target.instance).or_default().sending = Some(pending);
        w.set(self.drafts, drafts);
        true
    }

    pub(super) fn choice_status(self, r: &mut ReadCx<'_>, key: &ChoiceKey) -> ChoiceStatus {
        if let Some(options) = r.with(self.answered, |answered| answered.get(key).cloned()) {
            return ChoiceStatus::Selected(options);
        }
        if r.with(self.drafts, |drafts| {
            matches!(
                drafts.get(&key.instance).and_then(|draft| draft.sending.as_ref()),
                Some(PendingSend::Choice { key: pending, .. }) if pending == key
            )
        }) {
            ChoiceStatus::Pending
        } else {
            ChoiceStatus::Open
        }
    }

    pub(super) fn choice_enabled(self, r: &mut ReadCx<'_>, target: Target, shell: Shell) -> bool {
        self.send_ready(r, target, shell)
    }

    pub(super) fn send_choice(
        self,
        w: &mut WriteCx<'_>,
        target: Target,
        shell: Shell,
        key: ChoiceKey,
        options: Vec<String>,
        note: &str,
    ) -> bool {
        if w.read(|r| self.choice_status(r, &key)) != ChoiceStatus::Open {
            return false;
        }
        let text = crate::directives::choice_reply(&key.id, &options, note);
        self.send(w, target, shell, text, PendingSend::Choice { key, options })
    }

    pub(crate) fn render(
        self,
        b: &mut BuildCx<'_>,
        session: SessionId,
        instance: ProcInstance,
        shell: Shell,
    ) -> El {
        #[expect(
            clippy::arc_with_non_send_sync,
            reason = "Octara’s renderer environment takes Arc and runs the callbacks on the UI thread"
        )]
        let link_renderer = Arc::new(
            octara_markdown::MarkdownConfig::document()
                .text_recognizer(octara_markdown::TextRecognizer::new().mentions(|address| {
                    let handle = address.strip_prefix("@p")?;
                    (!handle.is_empty() && handle.bytes().all(|byte| byte.is_ascii_digit()))
                        .then(|| format!("octoii:proc/p{handle}"))
                }))
                .on_link(move |w, event| {
                    let Some(address) = event.href.strip_prefix("octoii:proc/") else {
                        return false;
                    };
                    use octara::model::input::{LinkEventKind, Modifiers};
                    if event.kind == LinkEventKind::Press
                        && event.modifiers.contains(Modifiers::META)
                        && let Ok(target) = address.parse()
                    {
                        shell.run(w, crate::model::Action::OpenPeek { target });
                    }
                    true
                }),
        );
        b.provide_env::<octara_markdown::MarkdownRendererKey>(link_renderer);
        let target = Target { session, instance };
        let entries =
            b.memo(move |r| r.with(self.snapshot, |snapshot| tail(snapshot, target).cloned()));
        let rows = b.derive_list(move |r| {
            r.with(entries, |tail| tail.as_deref().map_or_else(Vec::new, rows))
        });
        let status = b.memo(move |r| {
            r.with(self.snapshot, |snapshot| {
                if snapshot.unavailable {
                    return "Entries unavailable";
                }
                if !snapshot.agent_sessions.contains(&session) {
                    return "Loading entries…";
                }
                match tail(snapshot, target) {
                    None => "Entries unavailable",
                    Some(tail) if tail.cold_gap.is_some() => "Some entries are unavailable",
                    Some(tail) if tail.has_older_items => "Showing the most recent entries",
                    Some(tail) if tail.entries.is_empty() && tail.provisional.is_empty() => {
                        "No entries yet"
                    }
                    Some(_) => "",
                }
            })
        });
        let viewport = b.signal(None::<LayoutBox>);
        let content = b.signal(None::<LayoutBox>);
        let scroll = b.signal(Vec2::default());
        let at_bottom = b.memo(move |r| {
            let (Some(viewport), Some(content)) = (r.get(viewport), r.get(content)) else {
                return true;
            };
            content.rect.bottom() - viewport.rect.h - r.get(scroll).y <= 1.0
        });
        let scroll_id = format!("agent-tail-{instance:?}-{scroll:?}");
        let stream = vstack()
            .id(scroll_id.clone())
            .test_id("agent-tail")
            .grow(1.0)
            .min_width(0)
            .min_height(0)
            .scroll(Axis::Vertical)
            .follow_tail()
            .observe_scroll(scroll)
            .observe_geometry(viewport)
            .child(
                vstack()
                    .shrink(0.0)
                    .min_width(0)
                    .padding(spacing_steps(3.0))
                    .spacing(spacing_steps(3.0))
                    .observe_geometry(content)
                    .child(
                        caption(status)
                            .visible_when(move |r: &mut ReadCx<'_>| !r.get(status).is_empty()),
                    )
                    .child(each(rows, move |b, key, row| {
                        self.row(b, target, shell, key, row)
                    })),
            );
        vstack()
            .test_id("entry-main")
            .grow(1.0)
            .min_width(0)
            .min_height(0)
            .child(stream)
            .child(
                button("↓ Jump to bottom")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .test_id("agent-jump-to-bottom")
                    .on_tap(move |w| w.scroll_to_end(&scroll_id))
                    .build()
                    .visible_when(move |r: &mut ReadCx<'_>| !r.get(at_bottom)),
            )
            .child(self.composer(b, target, shell))
    }

    fn composer(self, b: &mut BuildCx<'_>, target: Target, shell: Shell) -> El {
        let instance = target.instance;
        let value = b.binding(
            move |r| {
                r.with(self.drafts, |drafts| {
                    drafts
                        .get(&instance)
                        .map_or_else(String::new, |draft| draft.text.clone())
                })
            },
            move |w, text| {
                let mut drafts = w.get(self.drafts);
                if drafts
                    .get(&instance)
                    .is_some_and(|draft| draft.sending.is_some())
                {
                    return;
                }
                if text.is_empty() {
                    drafts.remove(&instance);
                } else {
                    drafts.entry(instance).or_default().text = text;
                }
                w.set_if_changed(self.drafts, drafts);
            },
        );
        let sending = b.memo(move |r| {
            r.with(self.drafts, |drafts| {
                drafts
                    .get(&instance)
                    .is_some_and(|draft| draft.sending.is_some())
            })
        });
        let enabled = b.memo(move |r| self.send_ready(r, target, shell));
        let submit = move |w: &mut WriteCx<'_>| {
            let text = w.get(value);
            self.send(w, target, shell, text, PendingSend::Text);
        };
        let mode = b.memo(move |r| {
            r.with(self.snapshot, |snapshot| {
                let proc = record(snapshot, target)?;
                RunMode::from_modes(proc.work_mode, proc.access_mode)
            })
        });
        let can_configure = b.memo(move |r| {
            r.get(enabled)
                && r.with(self.intent, Option::is_none)
                && r.with(self.snapshot, |snapshot| {
                    record(snapshot, target).is_some_and(|proc| proc.kind == ProcKind::Agent)
                })
        });
        let configure = move |w: &mut WriteCx<'_>, choice| {
            w.get(can_configure)
                && (w.get(mode) == Some(choice)
                    || shell.post(
                        w,
                        Intent::Configure {
                            instance: target.instance,
                            mode: choice,
                        },
                    ))
        };
        let open_mode = b.signal(false);
        let mode_menu = button(move |r: &mut ReadCx<'_>| {
            let mode = r.get(mode);
            let label = mode.map_or("Custom mode", mode_label);
            if mode == Some(RunMode::Full) {
                rich().span(label, warning_span())
            } else {
                Rich::from(label)
            }
        })
        .label(move |r: &mut ReadCx<'_>| {
            Arc::<str>::from(r.get(mode).map_or_else(
                || "Custom run mode".to_owned(),
                |mode| format!("Run mode · {}", mode_label(mode)),
            ))
        })
        .pill()
        .control_size(ControlSize::Small)
        .test_id("agent-run-mode")
        .disabled(move |r: &mut ReadCx<'_>| !r.get(can_configure))
        .build()
        .popover(open_mode.into(), move |popover| {
            popover.content(move |_| {
                vstack().children(RUN_MODES.map(|choice| {
                    button(if choice == RunMode::Full {
                        rich().span(mode_label(choice), warning_span())
                    } else {
                        Rich::from(mode_label(choice))
                    })
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_tap(move |w| {
                        if configure(w, choice) || !w.get(can_configure) {
                            w.set(open_mode, false);
                        }
                    })
                }))
            })
        });
        let editor = text_field(value)
            .label("Message")
            .placeholder("Message")
            .test_id("agent-composer-input")
            .grow(1.0)
            .min_width(0)
            .disabled(move |r: &mut ReadCx<'_>| !r.get(enabled))
            .submit_on_enter()
            .on_submit(submit)
            .build()
            .on_key(move |w, event| {
                if event.key != Key::Tab
                    || event.modifiers != Modifiers::SHIFT
                    || !w.get(can_configure)
                {
                    return false;
                }
                if !event.repeat {
                    let current = w.get(mode);
                    let index = RUN_MODES.iter().position(|&item| Some(item) == current);
                    let next = index.map_or(RunMode::Auto, |index| {
                        RUN_MODES[(index + 1) % RUN_MODES.len()]
                    });
                    configure(w, next);
                }
                true
            });
        let composer = MarkdownComposer::bind_with_triggers(b, value, [TriggerConfig::new('/')]);
        let editor = composer.editor_with_completion(
            b,
            editor,
            move |r, query| {
                if query.range.start != 0
                    || query.range.end != r.with(value, String::len)
                    || !r.get(can_configure)
                {
                    return Vec::new();
                }
                let prefix = query.query.to_ascii_lowercase();
                RUN_MODES
                    .into_iter()
                    .map(|mode| mode_label(mode).to_ascii_lowercase())
                    .filter(|mode| mode.starts_with(&prefix))
                    .map(|mode| Completion::action(format!("/{mode}"), mode))
                    .collect()
            },
            move |w, item| {
                if let Some(choice) = RUN_MODES.into_iter().find(|&mode| {
                    item.action_key()
                        .is_some_and(|key| key.eq_ignore_ascii_case(mode_label(mode)))
                }) {
                    configure(w, choice);
                }
            },
        );
        let provider = b.memo(move |r| {
            r.with(self.snapshot, |snapshot| {
                record(snapshot, target).map_or_else(String::new, provider_label)
            })
        });
        let builtin = b.memo(move |r| {
            r.with(self.snapshot, |snapshot| {
                record(snapshot, target).is_some_and(|proc| proc.driver == DriverKind::Builtin)
            })
        });
        let idle = b.memo(move |r| {
            r.with(self.snapshot, |snapshot| {
                record(snapshot, target).is_some_and(|proc| proc.state == ProcState::Idle)
            })
        });
        let editable = b.memo(move |r| r.get(idle) && r.get(can_configure));
        let model = super::model_menu::view(b, shell, instance, provider, builtin, idle, editable);
        vstack()
            .shrink(0.0)
            .padding(spacing_steps(3.0))
            .spacing(spacing_steps(1.0))
            .test_id("agent-composer")
            .child(
                hstack()
                    .min_width(0)
                    .spacing(spacing_steps(2.0))
                    .child(editor)
                    .child(
                        button("Send")
                            .control_size(ControlSize::Small)
                            .test_id("agent-send")
                            .loading(sending)
                            .disabled(move |r: &mut ReadCx<'_>| {
                                !r.get(enabled) || r.with(value, |text| text.trim().is_empty())
                            })
                            .on_tap(submit),
                    ),
            )
            .child(
                hstack()
                    .min_width(0)
                    .align(Align::Center)
                    .child(mode_menu)
                    .child(hstack().grow(1.0))
                    .child(model),
            )
    }

    fn row(
        self,
        b: &mut BuildCx<'_>,
        target: Target,
        shell: Shell,
        key: &RowKey,
        row: RowSignal<Row>,
    ) -> El {
        match key.1 {
            RowKind::Explore => exploration(b, row),
            RowKind::Reasoning => reasoning(b, row),
            RowKind::UserMessage => message(b, target, row, None),
            RowKind::AssistantMessage => {
                message(b, target, row, Some((self, shell, key.0.clone())))
            }
            RowKind::Other => vstack().child(keyed(
                move |r| Content(r.try_get(row)),
                move |b, Content(value)| match value {
                    Some(Row::Item { seq, body }) => self.item(b, target, shell, *seq, body),
                    _ => hstack(),
                },
            )),
        }
    }

    fn item(
        self,
        b: &mut BuildCx<'_>,
        target: Target,
        shell: Shell,
        seq: Option<u64>,
        body: &EntryBody,
    ) -> El {
        match body {
            EntryBody::Action(action) => self.action(b, target, shell, seq, action),
            EntryBody::Plan(steps) => vstack()
                .test_id("entry-plan")
                .spacing(spacing_steps(1.0))
                .child(caption(format!(
                    "Plan · {} of {} complete",
                    steps
                        .iter()
                        .filter(|step| step.state == ExecState::Completed)
                        .count(),
                    steps.len(),
                )))
                .children(
                    steps
                        .iter()
                        .map(|step| step_title(step.label.clone(), step.state)),
                ),
            EntryBody::Interaction(interaction) => {
                let (title, summary) = match interaction.kind {
                    InteractionKind::Approval => {
                        ("Approval requested", interaction.summary.clone())
                    }
                    InteractionKind::Question => ("Question", interaction.summary.clone()),
                    InteractionKind::SecretRequest => (
                        "Secret requested",
                        "Complete this request on the host".into(),
                    ),
                };
                card()
                    .test_id("entry-interaction")
                    .child(caption(title))
                    .child(text(summary))
            }
            EntryBody::Artifact(artifact) => DocBlock::reference(&artifact.title),
            EntryBody::BrowserEvidence(evidence) => {
                if seq.is_some() && evidence.artifact.block.session_id == target.session {
                    DocBlock::browser_evidence(evidence, shell)
                } else {
                    DocBlock::reference(&evidence.artifact.title)
                }
            }
            EntryBody::Status(StatusEntry::Notice { kind, summary }) => card()
                .test_id("entry-notice")
                .child(caption(notice_label(*kind)))
                .child(text(summary.clone())),
            EntryBody::Status(StatusEntry::SubProc { instance, label }) => {
                self.subproc(b, target, shell, *instance, label)
            }
            EntryBody::Status(StatusEntry::Schedule(notice)) => shell.schedule_card(notice),
            EntryBody::Checkpoint { summary, .. } => caption(if summary.is_empty() {
                "Context reset"
            } else {
                "Context checkpoint"
            }),
            _ => hstack(),
        }
    }

    fn action(
        self,
        b: &mut BuildCx<'_>,
        target: Target,
        shell: Shell,
        seq: Option<u64>,
        action: &ProcAction,
    ) -> El {
        let row = vstack().test_id("entry-action").spacing(spacing_steps(1.0));
        match action {
            ProcAction::Command {
                label,
                command,
                state,
                exit_code,
            } => row
                .child(step_title(label.clone(), *state))
                .child(exit_code.filter(|code| *code != 0).map(|code| {
                    caption(format!("Exit code {code}")).foreground(ColorToken::Danger)
                }))
                .child(
                    command
                        .as_ref()
                        .filter(|_| *state == ExecState::Failed)
                        .map(|command| {
                            let command = command.clone();
                            disclosure(false)
                                .header(caption("Command"))
                                .content(move |_| code(command.clone()))
                                .build(b)
                        }),
                ),
            ProcAction::FileEdit {
                files,
                state,
                unified_patch,
            } => {
                let mut paths = HashSet::new();
                let mut edits = Vec::with_capacity(files.len());
                for file in files {
                    // The authorized reader resolves the first file with this exact path.
                    let first = paths.insert(&file.path);
                    let diff = file_diff(file);
                    let header = seq
                        .filter(|_| first && diff.can_open())
                        .map(|seq| RecordedFile {
                            proc: target.instance.proc_id,
                            seq,
                            path: file.path.clone(),
                        })
                        .map_or_else(
                            || text(file.path.clone()).text_wrap(TextWrap::Words),
                            |file| {
                                button(file.path.clone())
                                    .variant(ButtonVariant::Ghost)
                                    .control_size(ControlSize::Small)
                                    .test_id("entry-open-diff")
                                    .on_tap(move |w| {
                                        shell.post(
                                            w,
                                            Intent::Open {
                                                session: target.session,
                                                target: BlockTarget::Diff(file.clone()),
                                                place: BlockPlacement::Peek,
                                            },
                                        );
                                    })
                                    .build()
                            },
                        );
                    edits.push(DocBlock::diff(header, file.previous_path.as_deref(), &diff));
                }
                row.child(step_title("File edits", *state))
                    .children(edits)
                    .child(
                        unified_patch
                            .as_ref()
                            .filter(|patch| !patch.is_empty())
                            .map(|patch| {
                                DocBlock::diff(
                                    caption("Patch"),
                                    None,
                                    &DiffSource::Patch(Cow::Borrowed(patch)),
                                )
                            }),
                    )
            }
            ProcAction::ToolCall {
                name,
                state,
                summary,
            } => row
                .child(step_title(name.clone(), *state))
                .child(summary.as_ref().map(|summary| text(summary.clone()))),
            ProcAction::Explore { .. } => row,
        }
    }

    fn subproc(
        self,
        b: &mut BuildCx<'_>,
        source: Target,
        shell: Shell,
        instance: ProcInstance,
        label: &str,
    ) -> El {
        let child = move |snapshot: &WindowSnapshot| {
            snapshot
                .processes
                .iter()
                .find(|row| row.session_id == source.session && row.instance() == instance)
                .cloned()
        };
        let proc = b.memo(move |r| r.with(self.snapshot, child));
        let name = label.to_owned();
        let summary = move |r: &mut ReadCx<'_>| {
            r.with(proc, |proc| {
                proc.as_ref().map_or_else(
                    || name.clone(),
                    |proc| format!("{name} · {}", process_status(&proc.state)),
                )
            })
        };
        card().test_id("entry-subproc").child(
            button(summary)
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .test_id("entry-subproc-peek")
                .disabled(move |r: &mut ReadCx<'_>| {
                    instance == source.instance || r.with(proc, Option::is_none)
                })
                .on_tap(move |w| {
                    if !w.with(shell.security, Option::is_some)
                        && let Some(proc) = w.with(self.snapshot, child)
                    {
                        shell.choose_proc(w, &proc);
                    }
                }),
        )
    }
}

const RUN_MODES: [RunMode; 4] = [RunMode::Plan, RunMode::Ask, RunMode::Auto, RunMode::Full];

fn mode_label(mode: RunMode) -> &'static str {
    match mode {
        RunMode::Plan => "Plan",
        RunMode::Ask => "Ask",
        RunMode::Auto => "Auto",
        RunMode::Full => "Full",
    }
}

fn warning_span() -> Span {
    Span {
        color: Some(ColorToken::Warning.into()),
        ..Span::default()
    }
}

fn provider_label(proc: &ProcRecord) -> String {
    match &proc.driver {
        DriverKind::Direct {
            provider: DirectProvider::Claude,
        } => "Claude".into(),
        DriverKind::Direct {
            provider: DirectProvider::Codex,
        } => "Codex".into(),
        DriverKind::Acp { extension_id } => format!("ACP · {extension_id}"),
        DriverKind::Builtin => "Built-in".into(),
        DriverKind::Pty { .. } | DriverKind::RemoteCommand | DriverKind::RemoteTerminal => {
            String::new()
        }
    }
}

fn process_status(state: &ProcState) -> &'static str {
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

fn record(snapshot: &WindowSnapshot, target: Target) -> Option<&ProcRecord> {
    snapshot.processes.iter().find(|proc| {
        proc.session_id == target.session
            && proc.instance() == target.instance
            && proc.driver.has_entries()
    })
}

fn tail(snapshot: &WindowSnapshot, target: Target) -> Option<&Arc<ProcEntries>> {
    if !snapshot.agent_sessions.contains(&target.session) {
        return None;
    }
    record(snapshot, target)?;
    snapshot
        .proc_entries
        .get(&target.instance)
        .filter(|tail| tail.instance == target.instance)
}

#[derive(Clone, PartialEq)]
enum Row {
    Explore(Vec<ExploreStep>),
    Item { seq: Option<u64>, body: EntryBody },
}

#[derive(Clone, PartialEq)]
struct ExploreStep {
    operations: Vec<InspectOp>,
    state: ExecState,
}

#[derive(PartialEq)]
struct Content(Option<Row>);

impl fmt::Display for Content {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("entry")
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RowKind {
    Explore,
    Reasoning,
    UserMessage,
    AssistantMessage,
    Other,
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct RowKey(EntryKey, RowKind);

impl fmt::Display for RowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}/{:?}", self.0, self.1)
    }
}

impl Row {
    fn exploration(&self) -> &[ExploreStep] {
        match self {
            Self::Explore(steps) => steps,
            Self::Item { .. } => &[],
        }
    }
}

fn rows(tail: &ProcEntries) -> Vec<(RowKey, Row)> {
    let mut rows = Vec::new();
    for (seq, item) in tail
        .entries
        .iter()
        .map(|(seq, item)| (Some(*seq), item))
        .chain(tail.provisional.iter().map(|item| (None, item)))
    {
        if let EntryBody::Action(ProcAction::Explore { operations, state }) = &item.body {
            let step = ExploreStep {
                operations: operations.clone(),
                state: *state,
            };
            if let Some((_, Row::Explore(steps))) = rows.last_mut() {
                steps.push(step);
            } else {
                rows.push((
                    RowKey(item.key.clone(), RowKind::Explore),
                    Row::Explore(vec![step]),
                ));
            }
        } else {
            let kind = match &item.body {
                EntryBody::Reasoning { .. } => RowKind::Reasoning,
                EntryBody::Message {
                    role: MessageRole::User,
                    ..
                } => RowKind::UserMessage,
                EntryBody::Message {
                    role: MessageRole::Assistant,
                    ..
                } => RowKind::AssistantMessage,
                _ => RowKind::Other,
            };
            rows.push((
                RowKey(item.key.clone(), kind),
                Row::Item {
                    seq,
                    body: item.body.clone(),
                },
            ));
        }
    }
    rows
}

fn exploration(b: &mut BuildCx<'_>, row: RowSignal<Row>) -> El {
    disclosure(false)
        .id("entry-exploration")
        .header(text(move |r: &mut ReadCx<'_>| {
            r.try_with(row, |row| {
                let steps = row.exploration();
                let mut paths = HashSet::new();
                let mut searches = 0;
                for operation in steps.iter().flat_map(|step| &step.operations) {
                    match operation {
                        InspectOp::Read { path } => {
                            paths.insert(path);
                        }
                        InspectOp::Search { .. } => searches += 1,
                    }
                }
                let reading = match paths.len() {
                    0 => String::new(),
                    1 => "1 file".into(),
                    count => format!("{count} files"),
                };
                let searching = match searches {
                    0 => String::new(),
                    1 => "1 search".into(),
                    count => format!("{count} searches"),
                };
                let activity = match (paths.is_empty(), searches == 0) {
                    (false, false) => format!("{reading} · {searching}"),
                    (true, false) => searching,
                    (false, true) => reading,
                    (true, true) => return "Exploration".into(),
                };
                let verb = if steps
                    .iter()
                    .any(|step| matches!(step.state, ExecState::Running | ExecState::Pending))
                {
                    "Exploring"
                } else {
                    "Explored"
                };
                format!("{verb} {activity}")
            })
            .unwrap_or_default()
        }))
        .content(move |_| {
            keyed(
                move |r| Content(r.try_get(row)),
                move |_, Content(value)| {
                    vstack().spacing(spacing_steps(1.0)).children(
                        value.iter().flat_map(Row::exploration).flat_map(|step| {
                            step.operations.iter().map(|op| {
                                let label = match op {
                                    InspectOp::Read { path } => format!("Read {path}"),
                                    InspectOp::Search { query, label } => {
                                        query.as_deref().or(label.as_deref()).map_or_else(
                                            || "Search".into(),
                                            |term| format!("Search {term}"),
                                        )
                                    }
                                };
                                step_title(label, step.state)
                            })
                        }),
                    )
                },
            )
        })
        .build(b)
}

fn reasoning(b: &mut BuildCx<'_>, row: RowSignal<Row>) -> El {
    let finished = b.memo(move |r| {
        r.try_with(row, |row| matches!(row, Row::Item { seq: Some(_), .. }))
            .unwrap_or(false)
    });
    let source = move |r: &mut ReadCx<'_>| {
        r.try_with(row, |row| match row {
            Row::Item {
                body: EntryBody::Reasoning { detail, summary },
                ..
            } => {
                if detail.is_empty() {
                    summary.clone().unwrap_or_default()
                } else {
                    detail.clone()
                }
            }
            _ => String::new(),
        })
        .unwrap_or_default()
    };
    vstack()
        .child(
            caption(move |r: &mut ReadCx<'_>| {
                r.try_with(row, |row| {
                    let Row::Item {
                        body: EntryBody::Reasoning { summary, detail },
                        ..
                    } = row
                    else {
                        return "Thinking…".into();
                    };
                    summary
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or(detail)
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .map_or_else(|| "Thinking…".into(), |line| format!("Thinking · {line}"))
                })
                .unwrap_or_default()
            })
            .truncate()
            .visible_when(move |r: &mut ReadCx<'_>| !r.get(finished)),
        )
        .child(show(
            move |r| r.get(finished),
            move |b| {
                disclosure(false)
                    .id("entry-reasoning")
                    .header(caption("Thinking"))
                    .content(move |b| octara_markdown::markdown(b, source))
                    .build(b)
            },
        ))
}

pub(crate) fn message_test_id(session: SessionId, instance: ProcInstance, seq: u64) -> String {
    format!(
        "entry-message-source-{session}-{}-{}-{seq}",
        instance.proc_id, instance.instance_gen,
    )
}

fn message(
    b: &mut BuildCx<'_>,
    target: Target,
    row: RowSignal<Row>,
    assistant: Option<(AgentDocument, Shell, EntryKey)>,
) -> El {
    let source = move |r: &mut ReadCx<'_>| {
        r.try_with(row, |row| match row {
            Row::Item {
                body: EntryBody::Message { markdown, .. },
                ..
            } => markdown.clone(),
            _ => String::new(),
        })
        .unwrap_or_default()
    };
    let source_id = move |r: &mut ReadCx<'_>| {
        let id = r
            .try_with(row, |row| match row {
                Row::Item { seq, .. } => *seq,
                Row::Explore(_) => None,
            })
            .flatten()
            .map(|seq| message_test_id(target.session, target.instance, seq));
        Arc::<str>::from(id.unwrap_or_default())
    };
    let message = vstack().test_id("entry-message").min_width(0);
    let Some((document, shell, entry)) = assistant else {
        return message
            .background(ColorToken::Surface)
            .padding(spacing_steps(2.0))
            .child(octara_markdown::markdown(b, source).test_id(source_id));
    };
    let initial = b.read(source);
    let buffer = b.text_buffer(initial);
    b.watch(source, move |w, value, _| {
        let (len, suffix) = w.with_text(buffer, |current| {
            (current.len(), value.strip_prefix(current))
        });
        if let Some(suffix) = suffix {
            w.append_text(buffer, suffix);
        } else {
            w.splice_text(
                buffer,
                TextEdit::Splice {
                    range: 0..len,
                    insert: value.clone(),
                },
            );
        }
    });
    let finished = b.memo(move |r| {
        r.try_with(row, |row| matches!(row, Row::Item { seq: Some(_), .. }))
            .unwrap_or(false)
    });
    directives::install(b, document, shell, target, entry, buffer, finished);
    message.child(
        octara_markdown::markdown_stream(
            b,
            buffer,
            finished,
            octara_markdown::StreamingOptions {
                pace: false,
                ..Default::default()
            },
        )
        .test_id(source_id),
    )
}

pub(crate) fn card() -> El {
    vstack()
        .min_width(0)
        .fill_width()
        .background(ColorToken::Surface)
        .padding(spacing_steps(2.0))
        .spacing(spacing_steps(1.0))
}

pub(crate) fn caption(label: impl IntoText) -> El {
    text(label)
        .font(Font::Caption)
        .foreground(ColorToken::LabelSecondary)
}

fn code(value: String) -> El {
    text(value)
        .monospaced()
        .text_wrap(TextWrap::Words)
        .selectable(true)
}

fn step_title(label: impl Into<String>, state: ExecState) -> El {
    hstack()
        .min_width(0)
        .spacing(spacing_steps(2.0))
        .align(Align::Center)
        .child(text(label.into()))
        .child(
            caption(match state {
                ExecState::Pending => "Pending",
                ExecState::Running => "Running",
                ExecState::Completed => "Completed",
                ExecState::Failed => "Failed",
                ExecState::Cancelled => "Cancelled",
                ExecState::Unknown => "Unknown",
            })
            .shrink(0.0),
        )
}

fn notice_label(kind: NoticeKind) -> &'static str {
    match kind {
        NoticeKind::Information => "Notice",
        NoticeKind::Completed => "Completed",
        NoticeKind::Cancelled => "Cancelled",
        NoticeKind::Failed => "Failed",
        NoticeKind::Expired => "Expired",
        NoticeKind::NeedsHandoff => "Needs handoff",
        NoticeKind::Quota => "Quota",
        NoticeKind::Unknown => "Unknown",
    }
}

/// Shared rendering for authorized mounted content and inline document cards.
pub(crate) struct DocBlock;

impl DocBlock {
    pub(crate) fn memory(b: &mut BuildCx<'_>, source: &str) -> El {
        vstack()
            .grow(1.)
            .min_height(0)
            .fill_width()
            .scroll(Axis::Vertical)
            .selectable(true)
            .test_id("memory-doc-block")
            .child(octara_markdown::markdown(b, source.to_owned()))
    }
    pub(crate) fn mounted(block: &MountedBlock, shell: Shell) -> El {
        let kind = &block.pane.kind;
        if matches!(kind, BlockKind::Scene(_)) {
            return vstack()
                .expand()
                .min_width(0)
                .min_height(0)
                .child(super::scene::render(block));
        }
        let evidence = block.browser_evidence.as_deref().filter(|evidence| {
            matches!(kind, BlockKind::Artifact(_)) && evidence.artifact.block == block.pane.block
        });
        let Some(value) = block.text.as_deref() else {
            return evidence.map_or_else(
                || vstack().child(text("Content unavailable")),
                |evidence| Self::browser_evidence(evidence, shell),
            );
        };
        // Keep one text node containing the authorized UTF-8 source used by
        // selection, capture, and the daemon's AnchoredDraft verification.
        let content = match kind {
            BlockKind::Diff(_) => Self::diff_content(value),
            BlockKind::File(_) => text(value.to_owned()).monospaced(),
            BlockKind::Artifact(_) => text(value.to_owned()),
            _ => return vstack().child(text("Content unavailable")),
        }
        .test_id(chrome::pane_test_id(chrome::CONTENT, &block.pane))
        .text_wrap(TextWrap::Words)
        .fill_width();
        let document = vstack()
            .test_id(chrome::pane_test_id(chrome::PANE, &block.pane))
            .grow(1.0)
            .basis(0)
            .min_width(0)
            .min_height(0)
            .child(
                vstack()
                    .test_id(chrome::pane_test_id(chrome::REGION, &block.pane))
                    .grow(1.0)
                    .basis(0)
                    .min_width(0)
                    .min_height(0)
                    .scroll(Axis::Vertical)
                    .selectable(true)
                    .padding(spacing_steps(3.0))
                    .child(content),
            );
        if let Some(evidence) = evidence {
            vstack()
                .min_height(0.)
                .grow(1.)
                .child(Self::browser_evidence(evidence, shell))
                .child(document)
        } else {
            document
        }
    }

    fn diff(header: El, previous_path: Option<&str>, source: &DiffSource<'_>) -> El {
        let card = card()
            .test_id("entry-recorded-diff")
            .child(header)
            .child(previous_path.map(|path| caption(format!("Previously {path}"))));
        match source {
            DiffSource::Patch(value) => card.child((!value.is_empty()).then(|| {
                Self::diff_content(value)
                    .text_wrap(TextWrap::Words)
                    .selectable(true)
            })),
            DiffSource::Replacement { before, after } => card
                .child(before.map(|value| {
                    vstack()
                        .child(caption("Before"))
                        .child(code(value.to_owned()).foreground(ColorToken::Danger))
                }))
                .child(caption("After"))
                .child(code((*after).to_owned()).foreground(ColorToken::Success)),
            DiffSource::Unavailable => card,
        }
    }

    pub(crate) fn diff_content(value: &str) -> El {
        let mut source = Rich::from(value);
        let mut offset = 0;
        for line in value.split_inclusive('\n') {
            let end = offset + line.len();
            let color = match line.as_bytes().first() {
                Some(b'+') => Some(ColorToken::Success),
                Some(b'-') => Some(ColorToken::Danger),
                _ => None,
            };
            if let Some(color) = color {
                source = source.style_range(
                    offset..end,
                    Span {
                        color: Some(color.into()),
                        ..Span::default()
                    },
                );
            }
            offset = end;
        }
        text(source).monospaced()
    }

    fn reference(title: &str) -> El {
        card()
            .test_id("entry-artifact")
            .child(caption("Artifact"))
            .child(text(title.to_owned()))
    }

    fn browser_evidence(evidence: &BrowserEvidence, shell: Shell) -> El {
        let block = evidence.artifact.block;
        let address = chrome::browser_target_label(&evidence.target);
        card()
            .test_id("entry-browser-evidence")
            .child(caption("Browser evidence"))
            .child(text(evidence.artifact.title.clone()).text_wrap(TextWrap::Words))
            .child(caption(address).truncate())
            .child(
                button("Open in browser")
                    .control_size(ControlSize::Small)
                    .test_id("browser-evidence-open")
                    .disabled(move |r: &mut ReadCx<'_>| shell.browser_evidence(r, block).is_none())
                    .on_tap(move |w| shell.open_browser_evidence(w, block)),
            )
    }
}

enum DiffSource<'a> {
    Patch(Cow<'a, str>),
    Replacement {
        before: Option<&'a str>,
        after: &'a str,
    },
    Unavailable,
}

impl DiffSource<'_> {
    fn can_open(&self) -> bool {
        match self {
            Self::Patch(value) => !value.is_empty(),
            Self::Replacement { after, .. } => !after.is_empty(),
            Self::Unavailable => false,
        }
    }
}

fn file_diff(file: &FileEdit) -> DiffSource<'_> {
    if file.lines.is_empty() {
        return file
            .patch
            .as_ref()
            .map_or(DiffSource::Unavailable, |patch| DiffSource::Replacement {
                before: patch.before.as_deref(),
                after: &patch.after,
            });
    }
    let mut text = String::new();
    for line in &file.lines {
        text.push(match line.kind {
            DiffLineKind::Context => ' ',
            DiffLineKind::Added => '+',
            DiffLineKind::Removed => '-',
        });
        text.push_str(&line.text);
        text.push('\n');
    }
    DiffSource::Patch(Cow::Owned(text))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};
    use octoii_client::rpc::{AnchoredDraft, CiteRange, PaneRef, WindowCommand};
    use octoii_core::{
        AccessMode, BlockRef, DiffLine, DiffRef, EntryId, HostId, ProcEntry, ProcId, RunId,
        SessionRecord, WorkMode, WorkspaceId,
    };

    pub(in crate::surface) fn agent_snapshot() -> (WindowSnapshot, SessionId, ProcInstance) {
        let session = SessionId([1; 16]);
        let proc = ProcRecord {
            id: ProcId([2; 16]),
            instance_gen: 3,
            display_ref: "p2".into(),
            name: None,
            depth: 0,
            budget: Default::default(),
            isolation: Default::default(),
            session_id: session,
            kind: ProcKind::Agent,
            spawned_by: None,
            host: HostId::from_verification_bytes([0; 32]),
            driver: DriverKind::Builtin,
            provider_binding: None,
            account_source: Default::default(),
            access_mode: AccessMode::Auto,
            work_mode: WorkMode::Execute,
            state: ProcState::Running,
            cwd_hint: String::new(),
            created_ms: 0,
            exited_ms: None,
        };
        let instance = proc.instance();
        let snapshot = WindowSnapshot {
            sessions: vec![SessionRecord {
                id: session,
                workspace: WorkspaceId([3; 16]),
                title: "Build".into(),
                created_ms: 0,
            }],
            processes: vec![proc],
            agent_sessions: [session].into(),
            ..WindowSnapshot::default()
        };
        (snapshot, session, instance)
    }

    pub(in crate::surface) fn semantic(
        driver: &mut HeadlessDriver,
        window: WindowId,
        test_id: &str,
        action: SemanticAction,
    ) {
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [node] = tree.test_ids(test_id) else {
            panic!("expected a single {test_id} node");
        };
        let target = tree.guard(*node);
        let receipt = driver.execute(AgentRequest::new(
            Some(window),
            AgentCommand::Act {
                target,
                action: AgentAction::Semantic { action },
            },
        ));
        assert!(receipt.ok, "{receipt:?}");
    }

    #[test]
    fn recorded_diff_peek_keeps_exact_path_sequence_and_citation_bytes() {
        let (mut snapshot, session, instance) = agent_snapshot();
        let path = "src/./New Name.rs";
        let seq = 87;
        let file = FileEdit {
            path: path.into(),
            previous_path: Some("src/old_name.rs".into()),
            diff: None,
            patch: None,
            lines: vec![DiffLine {
                kind: DiffLineKind::Added,
                line: 3,
                text: "fn 日本語() {}".into(),
            }],
        };
        let entry = ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId("committed".into()),
            },
            dispatch_id: None,
            revision: 1,
            body: EntryBody::Action(ProcAction::FileEdit {
                files: vec![file.clone(), file],
                state: ExecState::Completed,
                unified_patch: None,
            }),
        };
        snapshot.proc_entries.insert(
            instance,
            Arc::new(ProcEntries {
                instance,
                entries: vec![(seq, entry.clone())],
                provisional: vec![ProcEntry {
                    key: EntryKey {
                        entry_id: EntryId("provisional".into()),
                        ..entry.key
                    },
                    ..entry
                }],
                cold_gap: None,
                has_older_items: false,
            }),
        );
        let mount = crate::WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
        chrome::update(&mount, driver.app_mut(), window, snapshot).unwrap();

        semantic(
            &mut driver,
            window,
            "entry-open-diff",
            SemanticAction::Activate,
        );
        let recording = RecordedFile {
            proc: instance.proc_id,
            seq,
            path: path.into(),
        };
        assert_eq!(
            chrome::take_intent(&mount, driver.app_mut(), window).unwrap(),
            Some(Intent::Open {
                session,
                target: BlockTarget::Diff(recording.clone()),
                place: BlockPlacement::Peek,
            }),
        );

        let block = MountedBlock {
            pane: PaneRef {
                block: BlockRef::recorded_diff(session, instance.proc_id, seq, path),
                kind: BlockKind::Diff(DiffRef {
                    path: path.into(),
                    base_revision: None,
                    head_revision: None,
                }),
                owner: instance,
                source_cursor: serde_json::from_value(serde_json::json!({
                    "volume": vec![0; 16], "epoch": 1, "seq": 1,
                    "key_epoch": 0, "head_hash": vec![0; 32],
                }))
                .unwrap(),
                recorded: Some(recording),
            },
            title: path.into(),
            text: Some("+fn 日本語() {}\n".into()),
            browser: None,
            browser_evidence: None,
        };
        chrome::display_command(
            &mount,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block: block.clone(),
                place: BlockPlacement::Replace,
                scope: Some(session),
                focus: false,
            },
        )
        .unwrap();

        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [content] = tree.test_ids(&chrome::pane_test_id(chrome::CONTENT, &block.pane)) else {
            panic!("expected a single source text node");
        };
        let rendered = &tree.text(*content).unwrap().text;
        assert_eq!(Some(rendered.as_ref()), block.text.as_deref());
        let range = CiteRange { start: 4, end: 13 };
        let draft = AnchoredDraft::cite(&block, range).unwrap();
        assert_eq!(draft.excerpt, "日本語");
        assert_eq!(draft.excerpt, &rendered[4..13]);
    }

    #[test]
    fn composer_retries_the_same_draft_until_the_exact_send_succeeds() {
        let (snapshot, _, instance) = agent_snapshot();
        let mount = crate::WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
        chrome::update(&mount, driver.app_mut(), window, snapshot).unwrap();
        let value = |driver: &HeadlessDriver| {
            let tree = driver.app().runtime().window(window).unwrap().tree();
            let [input] = tree.test_ids("agent-composer-input") else {
                panic!("expected a single composer");
            };
            tree.editor(*input).unwrap().value().to_owned()
        };
        let draft = "Retry 日本語";
        semantic(
            &mut driver,
            window,
            "agent-composer-input",
            SemanticAction::SetText(draft.into()),
        );
        for result in [Err("send rejected".into()), Ok(())] {
            semantic(&mut driver, window, "agent-send", SemanticAction::Activate);
            assert_eq!(value(&driver), draft);
            assert_eq!(
                chrome::take_intent(&mount, driver.app_mut(), window).unwrap(),
                Some(Intent::Send {
                    instance,
                    text: draft.into(),
                }),
            );
            let success = result.is_ok();
            chrome::complete_send(&mount, driver.app_mut(), window, instance, result).unwrap();
            assert_eq!(value(&driver), if success { "" } else { draft });
        }
    }

    #[test]
    fn only_committed_messages_expose_a_citation_source() {
        let (mut snapshot, session, instance) = agent_snapshot();
        let markdown = "Message 日本語";
        let entry = ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId("assistant".into()),
            },
            dispatch_id: None,
            revision: 1,
            body: EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: markdown.into(),
            },
        };
        let seq = 4;
        let source = message_test_id(session, instance, seq);
        let mount = crate::WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
        for committed in [false, true] {
            snapshot.proc_entries.insert(
                instance,
                Arc::new(ProcEntries {
                    instance,
                    entries: committed
                        .then(|| (seq, entry.clone()))
                        .into_iter()
                        .collect(),
                    provisional: (!committed).then(|| entry.clone()).into_iter().collect(),
                    cold_gap: None,
                    has_older_items: false,
                }),
            );
            chrome::update(&mount, driver.app_mut(), window, snapshot.clone()).unwrap();
            let tree = driver.app().runtime().window(window).unwrap().tree();
            if committed {
                let [root] = tree.test_ids(&source) else {
                    panic!("expected a single committed source");
                };
                assert!(tree.subtree(*root).any(|node| {
                    tree.text(node)
                        .is_some_and(|leaf| leaf.text.as_ref() == markdown)
                }));
            } else {
                assert!(tree.test_ids(&source).is_empty());
            }
        }
    }
}
