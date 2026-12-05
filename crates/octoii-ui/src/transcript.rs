//! Native, read-only Transcript Blocks backed by verified Session tails.

use std::{collections::HashSet, fmt, sync::Arc};

use octara::{prelude::*, view::IntoText};
use octara_kit::{
    ButtonVariant, ControlSize, PopoverState, PopupOptions, button, disclosure, popover, splitter,
};
use octoii_client::{
    projection::ProcTranscript,
    ui_os::{RecordedFile, WorkbenchSnapshot},
};
use octoii_core::proc_kernel::{
    BlockRef, DiffLineKind, DriverKind, Exploration, FileEdit, InteractionKind, MessageRole,
    NoticeKind, ProcInstance, ProcRecord, SessionId, StepState, TranscriptContent, TranscriptKey,
    TranscriptStatus, WorkStep,
};

use crate::workbench::{process_name, process_status};

#[derive(Clone, Copy)]
pub(crate) struct TranscriptView {
    snapshot: Signal<WorkbenchSnapshot>,
    session: Signal<Option<SessionId>>,
    process: Signal<Option<ProcInstance>>,
    secondary: Signal<Option<Secondary>>,
    open_diff: Signal<Option<(SessionId, RecordedFile)>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Target {
    block: BlockRef,
    instance: ProcInstance,
}

impl Target {
    fn new(session: SessionId, instance: ProcInstance) -> Self {
        Self {
            block: BlockRef::transcript(session, instance.proc_id),
            instance,
        }
    }

    fn session(self) -> SessionId {
        self.block.session_id
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}/{}", self.block, self.instance.instance_gen)
    }
}

#[derive(Clone, Eq, PartialEq)]
struct Secondary {
    source: Target,
    content: SecondaryContent,
}

#[derive(Clone, Eq, PartialEq)]
enum SecondaryContent {
    Transcript(Target),
    File {
        file: Arc<FileEdit>,
        citation: Option<RecordedFile>,
    },
    Patch(Arc<str>),
}

impl fmt::Display for Secondary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.content {
            SecondaryContent::Transcript(target) => write!(f, "transcript/{target}"),
            SecondaryContent::File { .. } | SecondaryContent::Patch(_) => {
                f.write_str("recorded-diff")
            }
        }
    }
}

impl TranscriptView {
    pub(crate) fn explicit_block(
        self,
        b: &mut BuildCx<'_>,
        session: SessionId,
        instance: ProcInstance,
    ) -> El {
        self.block(b, Target::new(session, instance), false)
    }
    pub fn new(
        b: &mut BuildCx<'_>,
        snapshot: Signal<WorkbenchSnapshot>,
        session: Signal<Option<SessionId>>,
        process: Signal<Option<ProcInstance>>,
    ) -> Self {
        Self {
            snapshot,
            session,
            process,
            secondary: b.signal(None),
            open_diff: b.signal(None),
        }
    }

    pub(crate) fn take_open_diff(self, w: &mut WriteCx<'_>) -> Option<(SessionId, RecordedFile)> {
        let request = w.get(self.open_diff);
        w.set_if_changed(self.open_diff, None);
        request
    }

    fn select(self, r: &mut ReadCx<'_>) -> Option<Target> {
        let target = Target::new(r.get(self.session)?, r.get(self.process)?);
        r.with(self.snapshot, |snapshot| {
            record(snapshot, target).map(|_| target)
        })
    }

    pub fn sync_selection(self, w: &mut WriteCx<'_>) {
        let valid = w.read(|r| {
            let Some(pane) = r.get(self.secondary) else {
                return true;
            };
            if self.select(r) != Some(pane.source) {
                return false;
            }
            r.with(self.snapshot, |snapshot| match pane.content {
                SecondaryContent::Transcript(target) => record(snapshot, target).is_some(),
                SecondaryContent::File { .. } | SecondaryContent::Patch(_) => {
                    tail(snapshot, pane.source).is_some()
                }
            })
        });
        if !valid {
            w.set(self.secondary, None);
        }
    }

    pub fn main_pane(self) -> View {
        keyed(
            move |r| OptionalPane(self.select(r)),
            move |b, OptionalPane(target)| {
                target.map_or_else(
                    || hstack().into_view(),
                    |target| {
                        self.block(b, target, true)
                            .test_id("transcript-main")
                            .into_view()
                    },
                )
            },
        )
    }

    pub fn layout(self, b: &mut BuildCx<'_>, compact: ReadSignal<SizeClass>, main: El) -> El {
        let geometry = b.signal(None::<LayoutBox>);
        let primary_fraction = b.signal(0.54_f32);
        let width = b.memo(move |r| r.get(geometry).map_or(0.0, |layout| layout.rect.w));
        let primary_width = b.binding(
            move |r| r.get(width) * r.get(primary_fraction),
            move |w, value| {
                let width = w.get(width);
                if width > 0.0 && value.is_finite() {
                    w.set_if_changed(primary_fraction, (value / width).clamp(0.35, 0.70));
                }
            },
        );
        hstack()
            .expand()
            .min_width(0)
            .min_height(0)
            .observe_geometry(geometry)
            .style_with(move |r, style| {
                if r.get(compact) == SizeClass::Compact {
                    style.direction(FlexDirection::Column)
                } else {
                    style
                }
            })
            .child(main)
            .child(show(
                move |r| {
                    r.get(compact) != SizeClass::Compact && r.with(self.secondary, Option::is_some)
                },
                move |b| {
                    splitter(primary_width)
                        .test_id("transcript-splitter")
                        .build(b)
                },
            ))
            .child(self.secondary_pane(compact, primary_fraction))
    }

    fn secondary_pane(self, compact: ReadSignal<SizeClass>, primary_fraction: Signal<f32>) -> View {
        keyed(
            move |r| OptionalPane(r.get(self.secondary)),
            move |b, OptionalPane(pane)| match pane {
                Some(pane) => self
                    .render_secondary(b, compact, primary_fraction, pane)
                    .into_view(),
                None => hstack().into_view(),
            },
        )
    }

    fn render_secondary(
        self,
        b: &mut BuildCx<'_>,
        compact: ReadSignal<SizeClass>,
        primary_fraction: Signal<f32>,
        pane: &Secondary,
    ) -> El {
        let content = match &pane.content {
            SecondaryContent::Transcript(target) => self.block(b, *target, false),
            SecondaryContent::File { file, citation } => {
                let cite = citation.as_ref().map(|diff| {
                    let request = (pane.source.session(), diff.clone());
                    button("Open for citation")
                        .control_size(ControlSize::Small)
                        .test_id("transcript-cite-diff")
                        .on_tap(move |w| {
                            w.set_if_changed(self.open_diff, Some(request.clone()));
                        })
                        .build()
                });
                recorded_diff(file, cite)
            }
            SecondaryContent::Patch(patch) => vstack()
                .spacing(spacing_steps(2.0))
                .child(text("Recorded patch").font(Font::Headline).level(3))
                .child(code(patch.to_string())),
        };
        vstack()
            .test_id("transcript-secondary-pane")
            .min_width(0)
            .min_height(0)
            .style_with(move |r, style| {
                if r.get(compact) == SizeClass::Compact {
                    style.fill_width().max_height(fraction(0.45))
                } else {
                    style
                        .width(fraction(1.0 - r.get(primary_fraction)))
                        .fill_height()
                }
            })
            .shrink(0.0)
            .padding(spacing_steps(4.0))
            .spacing(spacing_steps(3.0))
            .background(ColorToken::Surface)
            .scroll(Axis::Vertical)
            .child(
                button("Close pane")
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::Ghost)
                    .test_id("transcript-close-pane")
                    .on_tap(move |w| w.set(self.secondary, None)),
            )
            .child(content)
    }

    fn block(self, b: &mut BuildCx<'_>, target: Target, actions: bool) -> El {
        let transcript =
            b.memo(move |r| r.with(self.snapshot, |snapshot| tail(snapshot, target).cloned()));
        let rows = b.derive_list(move |r| {
            r.with(transcript, |tail| {
                tail.as_deref().map_or_else(Vec::new, rows)
            })
        });
        let status = b.memo(move |r| {
            r.with(self.snapshot, |snapshot| {
                if !snapshot.transcript_sessions.contains(&target.session()) {
                    return "Loading transcript…";
                }
                match tail(snapshot, target) {
                    None => "Transcript unavailable",
                    Some(tail) if tail.cold_gap.is_some() => {
                        "Part of the transcript is unavailable"
                    }
                    Some(tail) if tail.has_older_items => {
                        "Showing the most recent transcript entries"
                    }
                    Some(tail) if tail.items.is_empty() => "No transcript entries yet",
                    Some(_) => "",
                }
            })
        });
        vstack()
            .min_width(0)
            .fill_width()
            .spacing(spacing_steps(3.0))
            .child(
                text(move |r: &mut ReadCx<'_>| {
                    if actions {
                        "Transcript".into()
                    } else {
                        r.with(self.snapshot, |snapshot| {
                            record(snapshot, target)
                                .map_or_else(|| "Transcript".into(), process_name)
                        })
                    }
                })
                .font(Font::Headline)
                .level(3),
            )
            .child(
                text(status)
                    .font(Font::Caption)
                    .foreground(ColorToken::LabelSecondary)
                    .visible_when(move |r: &mut ReadCx<'_>| !r.get(status).is_empty()),
            )
            .child(each(rows, move |b, key, row| {
                self.row(b, target, key.1, row, actions)
            }))
    }

    fn row(
        self,
        b: &mut BuildCx<'_>,
        target: Target,
        kind: RowKind,
        row: RowSignal<Row>,
        actions: bool,
    ) -> El {
        match kind {
            RowKind::Explore => disclosure(false)
                .id("transcript-exploration")
                .header(text(move |r: &mut ReadCx<'_>| {
                    r.try_with(row, |row| {
                        let count = row.exploration().len();
                        if count == 1 {
                            "Exploration · 1 step".to_owned()
                        } else {
                            format!("Exploration · {count} steps")
                        }
                    })
                    .unwrap_or_default()
                }))
                .content(move |_| {
                    keyed(
                        move |r| Content(r.try_get(row)),
                        move |_, Content(value)| {
                            vstack().spacing(spacing_steps(2.0)).children(
                                value.iter().flat_map(Row::exploration).map(|step| {
                                    vstack()
                                        .spacing(spacing_steps(1.0))
                                        .child(step_title("Explore", step.state))
                                        .children(step.operations.iter().map(|op| match op {
                                            Exploration::Read { path } => {
                                                text(format!("Read {path}"))
                                            }
                                            Exploration::Search { query, label } => {
                                                let terms = query.as_deref().or(label.as_deref());
                                                text(terms.map_or_else(
                                                    || "Search".to_owned(),
                                                    |terms| format!("Search {terms}"),
                                                ))
                                            }
                                        }))
                                }),
                            )
                        },
                    )
                })
                .build(b),
            RowKind::Reasoning => disclosure(false)
                .id("transcript-reasoning")
                .header(
                    text(move |r: &mut ReadCx<'_>| {
                        r.try_with(row, |row| match row {
                            Row::Item {
                                content: TranscriptContent::Reasoning { summary, .. },
                                ..
                            } => summary
                                .as_deref()
                                .and_then(|summary| {
                                    summary.lines().find(|line| !line.trim().is_empty())
                                })
                                .map_or_else(
                                    || "Reasoning".into(),
                                    |summary| format!("Reasoning · {summary}"),
                                ),
                            _ => String::new(),
                        })
                        .unwrap_or_default()
                    })
                    .truncate(),
                )
                .content(move |b| {
                    octara_markdown::markdown(b, move |r: &mut ReadCx<'_>| {
                        r.try_with(row, |row| match row {
                            Row::Item {
                                content: TranscriptContent::Reasoning { detail, .. },
                                ..
                            } => detail.clone(),
                            _ => String::new(),
                        })
                        .unwrap_or_default()
                    })
                })
                .build(b),
            RowKind::Message => vstack()
                .test_id("transcript-message")
                .spacing(spacing_steps(2.0))
                .child(caption(move |r: &mut ReadCx<'_>| {
                    r.try_with(row, |row| match row {
                        Row::Item {
                            content:
                                TranscriptContent::Message {
                                    role: MessageRole::User,
                                    ..
                                },
                            ..
                        } => "You",
                        _ => "Assistant",
                    })
                    .unwrap_or_default()
                }))
                .child(octara_markdown::markdown(b, move |r: &mut ReadCx<'_>| {
                    r.try_with(row, |row| match row {
                        Row::Item {
                            content: TranscriptContent::Message { markdown, .. },
                            ..
                        } => markdown.clone(),
                        _ => String::new(),
                    })
                    .unwrap_or_default()
                })),
            RowKind::Other => vstack().child(keyed(
                move |r| Content(r.try_get(row)),
                move |b, Content(value)| match value {
                    Some(Row::Item { seq, content }) => {
                        self.item(b, target, *seq, content, actions)
                    }
                    _ => hstack(),
                },
            )),
        }
    }

    fn item(
        self,
        b: &mut BuildCx<'_>,
        target: Target,
        seq: Option<u64>,
        content: &TranscriptContent,
        actions: bool,
    ) -> El {
        match content {
            TranscriptContent::WorkStep(step) => self.work_step(target, seq, step, actions),
            TranscriptContent::Plan(steps) => vstack()
                .test_id("transcript-plan")
                .spacing(spacing_steps(1.0))
                .child(caption(format!(
                    "Plan · {} of {} complete",
                    steps
                        .iter()
                        .filter(|step| step.state == StepState::Completed)
                        .count(),
                    steps.len(),
                )))
                .children(
                    steps
                        .iter()
                        .map(|step| step_title(step.label.clone(), step.state)),
                ),
            TranscriptContent::Interaction(interaction) => {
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
                    .test_id("transcript-interaction")
                    .child(caption(title))
                    .child(text(summary))
            }
            TranscriptContent::ArtifactRef(artifact) => card()
                .test_id("transcript-artifact")
                .child(caption("Artifact"))
                .child(text(artifact.title.clone())),
            TranscriptContent::Status(TranscriptStatus::Notice { kind, summary }) => card()
                .test_id("transcript-notice")
                .child(caption(notice_label(*kind)))
                .child(text(summary.clone())),
            TranscriptContent::Status(TranscriptStatus::SubProc { instance, label }) => self
                .subproc(
                    b,
                    target,
                    Target::new(target.session(), *instance),
                    label,
                    actions,
                ),
            _ => hstack(),
        }
    }

    fn work_step(self, target: Target, seq: Option<u64>, step: &WorkStep, actions: bool) -> El {
        let row = vstack()
            .test_id("transcript-work-step")
            .spacing(spacing_steps(2.0));
        match step {
            WorkStep::Command {
                label,
                command,
                state,
                exit_code,
            } => row
                .child(step_title(label.clone(), *state))
                .child(command.as_ref().map(|command| code(command.clone())))
                .child(exit_code.map(|exit_code| caption(format!("Exit code {exit_code}")))),
            WorkStep::FileEdit {
                files,
                state,
                unified_patch,
            } => {
                let mut paths = HashSet::new();
                row.child(step_title("File edits", *state))
                    .children(files.iter().map(|file| {
                        if !actions {
                            return text(file.path.clone());
                        }
                        // The daemon resolves the first exact path in this committed item.
                        let first = paths.insert(&file.path);
                        if file.lines.is_empty() && file.patch.is_none() {
                            return text(file.path.clone());
                        }
                        let has_text = !file.lines.is_empty()
                            || file
                                .patch
                                .as_ref()
                                .is_some_and(|patch| !patch.after.is_empty());
                        let citation = seq.filter(|_| first && has_text).map(|seq| RecordedFile {
                            proc: target.instance.proc_id,
                            seq,
                            path: file.path.clone(),
                        });
                        self.open_secondary(
                            target,
                            SecondaryContent::File {
                                file: Arc::new(file.clone()),
                                citation,
                            },
                            &file.path,
                        )
                        .test_id("transcript-open-diff")
                    }))
                    .child(
                        unified_patch
                            .as_ref()
                            .filter(|patch| !patch.is_empty() && actions)
                            .map(|patch| {
                                self.open_secondary(
                                    target,
                                    SecondaryContent::Patch(Arc::from(patch.as_str())),
                                    "View recorded patch",
                                )
                            }),
                    )
            }
            WorkStep::ToolCall {
                name,
                state,
                summary,
            } => row
                .child(step_title(name.clone(), *state))
                .child(summary.as_ref().map(|summary| text(summary.clone()))),
            WorkStep::Explore { .. } => row,
        }
    }

    fn open_secondary(self, source: Target, content: SecondaryContent, label: &str) -> El {
        button(label.to_owned())
            .variant(ButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .on_tap(move |w| {
                if w.read(|r| self.select(r)) == Some(source) {
                    w.set_if_changed(
                        self.secondary,
                        Some(Secondary {
                            source,
                            content: content.clone(),
                        }),
                    );
                }
            })
            .build()
    }

    fn subproc(
        self,
        b: &mut BuildCx<'_>,
        source: Target,
        target: Target,
        label: &str,
        actions: bool,
    ) -> El {
        let child = b.memo(move |r| {
            r.with(self.snapshot, |snapshot| {
                record(snapshot, target)
                    .map(|proc| (process_name(proc), process_status(&proc.state)))
            })
        });
        let card = card()
            .test_id("transcript-subproc")
            .child(caption("Subprocess"))
            .child(text(label.to_owned()))
            .child(text(move |r: &mut ReadCx<'_>| {
                r.with(child, |child| {
                    child.as_ref().map_or_else(
                        || "Unavailable".into(),
                        |(name, status)| format!("{name} · {status}"),
                    )
                })
            }));
        if !actions || source == target {
            return card;
        }
        card.child(show(
            move |r| r.with(child, Option::is_some),
            move |b| {
                let state = PopoverState::new(b, false);
                popover(state)
                    .test_id("transcript-subproc-peek")
                    .popup(PopupOptions::default().width(380).max_height(380))
                    .trigger(button("Peek").control_size(ControlSize::Small).build())
                    .content(move |b| {
                        vstack()
                            .spacing(spacing_steps(3.0))
                            .child(
                                button("Open in split pane")
                                    .test_id("transcript-promote-peek")
                                    .control_size(ControlSize::Small)
                                    .autofocus()
                                    .on_tap(move |w| {
                                        if w.read(|r| self.select(r)) == Some(source)
                                            && w.with(self.snapshot, |snapshot| {
                                                record(snapshot, target).is_some()
                                            })
                                        {
                                            w.set_if_changed(
                                                self.secondary,
                                                Some(Secondary {
                                                    source,
                                                    content: SecondaryContent::Transcript(target),
                                                }),
                                            );
                                        }
                                        state.set_open(w, false);
                                    }),
                            )
                            .child(self.block(b, target, false))
                    })
                    .build(b)
            },
        ))
    }
}

fn record(snapshot: &WorkbenchSnapshot, target: Target) -> Option<&ProcRecord> {
    snapshot.processes.iter().find(|proc| {
        proc.session_id == target.session()
            && proc.instance() == target.instance
            && !matches!(proc.driver, DriverKind::Pty { .. })
    })
}

fn tail(snapshot: &WorkbenchSnapshot, target: Target) -> Option<&Arc<ProcTranscript>> {
    if !snapshot.transcript_sessions.contains(&target.session()) {
        return None;
    }
    snapshot.transcripts.get(&target.instance)
}

#[derive(PartialEq)]
struct OptionalPane<T>(Option<T>);

impl<T: fmt::Display> fmt::Display for OptionalPane<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(pane) => pane.fmt(f),
            None => f.write_str("none"),
        }
    }
}

#[derive(Clone, PartialEq)]
enum Row {
    Exploration(Vec<ExploreStep>),
    Item {
        seq: Option<u64>,
        content: TranscriptContent,
    },
}

#[derive(Clone, PartialEq)]
struct ExploreStep {
    operations: Vec<Exploration>,
    state: StepState,
}

#[derive(PartialEq)]
struct Content(Option<Row>);

impl fmt::Display for Content {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("content")
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RowKind {
    Explore,
    Reasoning,
    Message,
    Other,
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct RowKey(TranscriptKey, RowKind);

impl fmt::Display for RowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}/{:?}", self.0, self.1)
    }
}

impl Row {
    fn kind(&self) -> RowKind {
        match self {
            Self::Exploration(_) => RowKind::Explore,
            Self::Item {
                content: TranscriptContent::Reasoning { .. },
                ..
            } => RowKind::Reasoning,
            Self::Item {
                content: TranscriptContent::Message { .. },
                ..
            } => RowKind::Message,
            Self::Item { .. } => RowKind::Other,
        }
    }

    fn exploration(&self) -> &[ExploreStep] {
        match self {
            Self::Exploration(steps) => steps,
            Self::Item { .. } => &[],
        }
    }
}

fn rows(tail: &ProcTranscript) -> Vec<(RowKey, Row)> {
    let mut rows = Vec::new();
    for (seq, item) in tail
        .items
        .iter()
        .map(|(seq, item)| (Some(*seq), item))
        .chain(tail.provisional.iter().map(|item| (None, item)))
    {
        match &item.content {
            TranscriptContent::WorkStep(WorkStep::Explore { operations, state }) => {
                let step = ExploreStep {
                    operations: operations.clone(),
                    state: *state,
                };
                if let Some((_, Row::Exploration(steps))) = rows.last_mut() {
                    steps.push(step);
                } else {
                    rows.push((
                        RowKey(item.key.clone(), RowKind::Explore),
                        Row::Exploration(vec![step]),
                    ));
                }
            }
            content => {
                let row = Row::Item {
                    seq,
                    content: content.clone(),
                };
                rows.push((RowKey(item.key.clone(), row.kind()), row));
            }
        }
    }
    rows
}

fn card() -> El {
    vstack()
        .min_width(0)
        .fill_width()
        .background(ColorToken::Surface)
        .padding(spacing_steps(3.0))
        .spacing(spacing_steps(1.0))
}

fn caption(label: impl IntoText) -> El {
    text(label)
        .font(Font::Caption)
        .foreground(ColorToken::LabelSecondary)
}

fn code(value: String) -> El {
    text(value).monospaced().selectable(true)
}

fn step_title(label: impl Into<String>, state: StepState) -> El {
    hstack()
        .min_width(0)
        .spacing(spacing_steps(2.0))
        .align(Align::Center)
        .child(text(label.into()))
        .child(
            caption(match state {
                StepState::Pending => "Pending",
                StepState::Running => "Running",
                StepState::Completed => "Completed",
                StepState::Failed => "Failed",
                StepState::Cancelled => "Cancelled",
                StepState::Unknown => "Unknown",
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

fn recorded_diff(file: &FileEdit, cite: Option<El>) -> El {
    let mut body = vstack()
        .test_id("transcript-recorded-diff")
        .spacing(spacing_steps(2.0))
        .min_width(0)
        .child(text(file.path.clone()).font(Font::Headline).level(3))
        .child(
            file.previous_path
                .as_ref()
                .map(|path| caption(format!("Previously {path}"))),
        )
        .child(cite);
    if !file.lines.is_empty() {
        for line in &file.lines {
            let (mark, color) = match line.kind {
                DiffLineKind::Context => (' ', ColorToken::Label),
                DiffLineKind::Added => ('+', ColorToken::Success),
                DiffLineKind::Removed => ('-', ColorToken::Danger),
            };
            body = body
                .child(code(format!("{:>4} {mark} {}", line.line, line.text)).foreground(color));
        }
    } else if let Some(patch) = &file.patch {
        body = body
            .child(patch.before.as_ref().map(|before| {
                vstack()
                    .child(caption("Before"))
                    .child(code(before.clone()))
            }))
            .child(caption("After"))
            .child(code(patch.after.clone()));
    }
    body
}
