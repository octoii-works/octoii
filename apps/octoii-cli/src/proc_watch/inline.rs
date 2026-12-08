use std::{
    collections::{BTreeSet, VecDeque},
    io,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use octara::{
    prelude::*,
    runtime::TaskCx,
    tui::{ScrollbackCommit, TuiScrollbackKey},
};
use octara_host_tui::{ScreenMode, TuiOptions};
use octara_tui_kit::{
    BorderStyle, Composer, ComposerOptions, PasteAttachmentPolicy, ThinkingSummary, composer,
    panel, thinking_block,
};
use octoii_core::{
    EntryBody, EntryKey, MessageRole, ProcAction, ProcEntry, ProcRecord, SessionId, StatusEntry,
};
use octoii_protocol::directives::{
    Choice, ChoiceMode, Reference, choice_reply, committed_choices, committed_references,
};
use tokio::sync::{
    mpsc::{Receiver, Sender, error::TrySendError},
    oneshot,
};

use super::{Command, Update, directives};

const HISTORY_BATCH: usize = 12;
const COMPOSER: &str = "proc-watch-composer";
const CHOICE_PICKER: &str = "proc-watch-choice";

pub(super) fn run(
    proc: ProcRecord,
    updates: Receiver<Update>,
    commands: Sender<Command>,
) -> io::Result<()> {
    octara_host_tui::run(options(), move |build| {
        mount(build, proc, updates, commands)
    })
}

fn options() -> TuiOptions {
    TuiOptions {
        screen: ScreenMode::SplitFooter {
            max_live_rows: 13,
            exit: Default::default(),
        },
        ..TuiOptions::default()
    }
}

fn mount(
    build: &mut BuildCx<'_>,
    proc: ProcRecord,
    mut updates: Receiver<Update>,
    commands: Sender<Command>,
) -> El {
    let footer = Footer::new(build);
    let session = proc.session_id;
    let records = build.signal(Arc::<[ProcRecord]>::from([proc]));
    let references = build.signal(Vec::<Reference>::new());
    let window = build.window();
    let scrollback = build
        .env_key::<TuiScrollbackKey>()
        .expect("split footer provides native scrollback");
    build.spawn("Proc updates", move |task| async move {
        let mut next = updates.recv().await;
        let mut thinking_since = None;
        let mut live_entries: Vec<ProcEntry> = Vec::new();
        while let Some(update) = next.take() {
            if let Update::Committed(entry) = update {
                let mut entries = vec![entry];
                while entries.len() < HISTORY_BATCH {
                    match updates.try_recv() {
                        Ok(Update::Committed(entry)) => entries.push(entry),
                        Ok(update) => {
                            next = Some(update);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                let Some(catalogue) = task.write(|write| {
                    let previous = live_entries.len();
                    live_entries
                        .retain(|live| !entries.iter().any(|committed| committed.key == live.key));
                    if live_entries.len() != previous {
                        write.set_if_changed(
                            footer.live,
                            Live::summarize(&live_entries, task.now(), &mut thinking_since),
                        );
                    }
                    footer.committed(write, &entries, references);
                    write.get(records)
                }) else {
                    return;
                };
                if !commit(&task, &scrollback, entries, session, catalogue).await {
                    return;
                }
            } else if matches!(update, Update::End) {
                break;
            } else if task
                .write(|write| match update {
                    Update::Live(entries) => {
                        live_entries = entries;
                        let live = Live::summarize(&live_entries, task.now(), &mut thinking_since);
                        write.set_if_changed(footer.live, live);
                    }
                    Update::Status(status) => {
                        write.set_if_changed(footer.status, single_line(&status));
                    }
                    Update::Receipt(result) => footer.receipt(write, result),
                    Update::Procs(procs) => write.set(records, procs),
                    Update::Committed(_) | Update::End => unreachable!(),
                })
                .is_none()
            {
                return;
            }
            task.checkpoint().await;
            if next.is_none() {
                next = updates.recv().await;
            }
        }
        task.write(|write| write.close_window(window));
    });
    footer.view(build, session, records, references, commands)
}

async fn commit(
    task: &TaskCx,
    scrollback: &ScrollbackCommit,
    entries: Vec<ProcEntry>,
    session: SessionId,
    records: Arc<[ProcRecord]>,
) -> bool {
    let entries = Rc::new(entries);
    loop {
        let (retired, rendered) = oneshot::channel();
        let entries = entries.clone();
        let records = records.clone();
        let view = scoped(move |build| {
            // The history layout retires this scope only after encoding the batch.
            build.on_cleanup(move |_| {
                let _ = retired.send(());
            });
            vstack().fill_width().children(
                entries
                    .iter()
                    .map(|entry| committed_view(entry, session, &records)),
            )
        });
        match task.write(|_| scrollback.commit(view)) {
            Some(true) => return rendered.await.is_ok(),
            Some(false) => task.sleep(Duration::from_millis(17)).await,
            None => return false,
        }
    }
}

fn committed_view(entry: &ProcEntry, session: SessionId, records: &Arc<[ProcRecord]>) -> View {
    let content = match &entry.body {
        EntryBody::Message {
            role: MessageRole::Assistant,
            markdown,
        } => {
            return directives::message(markdown.clone(), session, records.clone());
        }
        EntryBody::Message {
            role: MessageRole::User,
            markdown,
        } => format!("> {}", clean(markdown)),
        EntryBody::Reasoning { summary, .. } => {
            summary.as_deref().map(single_line).unwrap_or_default()
        }
        EntryBody::Action(action) => action_line(action),
        EntryBody::Plan(steps) => steps
            .iter()
            .map(|step| format!("- {:?} · {}", step.state, single_line(&step.label)))
            .collect::<Vec<_>>()
            .join("\n"),
        EntryBody::Interaction(prompt) => {
            format!("{:?} · {}", prompt.kind, single_line(&prompt.summary))
        }
        EntryBody::Artifact(artifact) => format!("Artifact · {}", single_line(&artifact.title)),
        EntryBody::BrowserEvidence(evidence) => format!(
            "Browser evidence · {} · {}",
            single_line(&evidence.artifact.title),
            evidence.artifact.block,
        ),
        EntryBody::Status(StatusEntry::SubProc { label, .. }) => {
            format!("Subprocess · {}", single_line(label))
        }
        EntryBody::Status(StatusEntry::Notice { kind, summary }) => {
            format!("{kind:?} · {}", single_line(summary))
        }
        EntryBody::Status(StatusEntry::Schedule(notice)) => {
            format!(
                "Schedule · {} · {:?}",
                single_line(&notice.title),
                notice.kind
            )
        }
        EntryBody::Checkpoint { summary, .. } if summary.is_empty() => "Context reset".into(),
        EntryBody::Checkpoint { .. } => "Context checkpoint".into(),
    };
    if content.is_empty() {
        View::empty()
    } else {
        text(content).fill_width().into_view()
    }
}

fn action_line(action: &ProcAction) -> String {
    match action {
        ProcAction::Explore { operations, state } => {
            format!("{state:?} · {} inspection steps", operations.len())
        }
        ProcAction::Command { label, state, .. } => format!("{state:?} · {}", single_line(label)),
        ProcAction::FileEdit { files, state, .. } => format!("{state:?} · {} files", files.len()),
        ProcAction::ToolCall {
            name,
            state,
            summary,
        } => format!(
            "{state:?} · {}",
            single_line(summary.as_deref().unwrap_or(name))
        ),
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

fn single_line(text: &str) -> String {
    clean(text.lines().next().unwrap_or_default())
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Live {
    thinking: Option<ThinkingSummary>,
    action: String,
    tail: String,
}

impl Live {
    fn summarize(
        entries: &[ProcEntry],
        now: Duration,
        thinking_since: &mut Option<Duration>,
    ) -> Self {
        let mut live = Self::default();
        for entry in entries {
            match &entry.body {
                EntryBody::Reasoning { summary, .. } => {
                    let start = *thinking_since.get_or_insert(now);
                    let thinking = live.thinking.get_or_insert_with(|| ThinkingSummary {
                        elapsed: now.saturating_sub(start),
                        steps: Vec::new(),
                    });
                    if thinking.steps.len() < 2
                        && let Some(summary) =
                            summary.as_deref().filter(|summary| !summary.is_empty())
                    {
                        thinking.steps.push(single_line(summary));
                    }
                }
                EntryBody::Action(action) => live.action = action_line(action),
                EntryBody::Interaction(prompt) => {
                    live.action = format!("{:?} · {}", prompt.kind, single_line(&prompt.summary))
                }
                EntryBody::Message {
                    role: MessageRole::Assistant,
                    markdown,
                } => {
                    live.tail = single_line(
                        markdown
                            .lines()
                            .rev()
                            .find(|line| !line.trim().is_empty())
                            .unwrap_or_default(),
                    );
                }
                _ => {}
            }
        }
        if live.thinking.is_none() {
            *thinking_since = None;
        }
        live
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ChoiceKey {
    entry: EntryKey,
    id: String,
}

struct OpenChoice {
    key: ChoiceKey,
    choice: Choice,
    cursor: usize,
    selected: BTreeSet<String>,
}

#[derive(Clone)]
struct StagedChoice {
    key: ChoiceKey,
    prefix: String,
    options: Vec<String>,
}

impl StagedChoice {
    fn note<'a>(&self, draft: &'a str) -> Option<&'a str> {
        let suffix = draft.strip_prefix(&self.prefix)?;
        if suffix.is_empty() {
            Some(suffix)
        } else {
            suffix.strip_prefix("\n\n")
        }
    }
}

#[derive(Default)]
struct Choices {
    open: VecDeque<OpenChoice>,
    answered: BTreeSet<ChoiceKey>,
    staged: Option<StagedChoice>,
    last_selected: String,
}

impl Choices {
    fn update(&mut self, entry: &EntryKey, choices: Vec<Choice>) -> (bool, bool) {
        let staged_changed = self.staged.as_ref().is_some_and(|staged| {
            staged.key.entry == *entry
                && self
                    .open
                    .iter()
                    .find(|open| open.key == staged.key)
                    .is_none_or(|open| !choices.contains(&open.choice))
        });
        if staged_changed {
            self.staged = None;
        }
        let previous = self.open.len();
        self.open.retain(|open| {
            open.key.entry != *entry || choices.iter().any(|choice| choice.id == open.key.id)
        });
        let mut changed = self.open.len() != previous;
        for choice in choices.into_iter().rev() {
            let key = ChoiceKey {
                entry: entry.clone(),
                id: choice.id.clone(),
            };
            if self.answered.contains(&key) {
                continue;
            }
            if let Some(open) = self.open.iter_mut().find(|item| item.key == key) {
                if open.choice != choice {
                    open.selected
                        .retain(|id| choice.options.iter().any(|option| option.id == *id));
                    open.cursor = open.cursor.min(choice.options.len().saturating_sub(1));
                    open.choice = choice;
                    changed = true;
                }
            } else {
                self.open.push_front(OpenChoice {
                    key,
                    choice,
                    cursor: 0,
                    selected: BTreeSet::new(),
                });
                changed = true;
            }
        }
        (changed, staged_changed)
    }

    fn accept(&mut self, staged: StagedChoice) -> bool {
        self.answered.insert(staged.key.clone());
        self.open.retain(|open| open.key != staged.key);
        self.last_selected = format!("Selected · {}", staged.options.join(", "));
        if self
            .staged
            .as_ref()
            .is_some_and(|current| current.key == staged.key)
        {
            self.staged = None;
        }
        true
    }

    fn stage(&mut self, draft: &str) -> Option<String> {
        let open = self.open.front()?;
        let options = match open.choice.mode {
            ChoiceMode::Single => vec![open.choice.options.get(open.cursor)?.id.clone()],
            ChoiceMode::Multi => open
                .choice
                .options
                .iter()
                .filter(|option| open.selected.contains(&option.id))
                .map(|option| option.id.clone())
                .collect(),
        };
        if !open.choice.accepts(&options) {
            return None;
        }
        let note = self
            .staged
            .as_ref()
            .and_then(|staged| staged.note(draft))
            .unwrap_or(draft);
        let text = choice_reply(&open.key.id, &options, note);
        self.staged = Some(StagedChoice {
            key: open.key.clone(),
            prefix: choice_reply(&open.key.id, &options, ""),
            options,
        });
        Some(text)
    }
}

#[derive(Clone)]
struct Sent {
    text: String,
    choice: Option<StagedChoice>,
}

#[derive(Clone, Copy)]
struct Footer {
    composer: Composer,
    draft: Signal<String>,
    confirmation: Signal<Option<String>>,
    pending: Signal<Option<Sent>>,
    choices: Signal<Choices>,
    live: Signal<Live>,
    feedback: Signal<String>,
    status: Signal<String>,
}

impl Footer {
    fn new(build: &mut BuildCx<'_>) -> Self {
        let draft = build.signal(String::new());
        Self {
            composer: Composer::new(
                build,
                draft,
                PasteAttachmentPolicy {
                    enabled: false,
                    ..Default::default()
                },
            ),
            draft,
            confirmation: build.signal(None),
            pending: build.signal(None),
            choices: build.signal(Choices::default()),
            live: build.signal(Live::default()),
            feedback: build.signal(String::new()),
            status: build.signal(String::new()),
        }
    }

    fn committed(
        self,
        write: &mut WriteCx<'_>,
        entries: &[ProcEntry],
        references: Signal<Vec<Reference>>,
    ) {
        for entry in entries {
            if let EntryBody::Message {
                role: MessageRole::Assistant,
                markdown,
            } = &entry.body
            {
                let mut staged_changed = false;
                write.mutate(self.choices, |choices| {
                    let (changed, invalidated) =
                        choices.update(&entry.key, committed_choices(markdown));
                    staged_changed = invalidated;
                    changed || invalidated
                });
                if staged_changed {
                    write.set(self.confirmation, None);
                }
                write.set_if_changed(references, committed_references(markdown));
            }
        }
    }

    fn prepare(self, write: &mut WriteCx<'_>) {
        let draft = write.get(self.draft);
        if !draft.trim().is_empty() && write.with(self.pending, Option::is_none) {
            write.set(self.confirmation, Some(draft));
        }
    }

    fn send(self, write: &mut WriteCx<'_>, commands: &Sender<Command>) {
        let draft = write.get(self.draft);
        if !write.with(self.confirmation, |prepared| {
            prepared.as_ref() == Some(&draft)
        }) || write.with(self.pending, Option::is_some)
        {
            return;
        }
        let choice = write.with(self.choices, |choices| {
            choices
                .staged
                .as_ref()
                .filter(|staged| staged.note(&draft).is_some())
                .cloned()
        });
        match commands.try_send(Command::Send(draft.clone())) {
            Ok(()) => {
                write.set(self.confirmation, None);
                write.set(
                    self.pending,
                    Some(Sent {
                        text: draft,
                        choice,
                    }),
                );
                write.set(self.feedback, "Sending…".into());
            }
            Err(TrySendError::Full(_)) => write.set(self.feedback, "Send queue is busy".into()),
            Err(TrySendError::Closed(_)) => {
                write.set(self.feedback, "Process connection is closed".into())
            }
        }
    }

    fn receipt(self, write: &mut WriteCx<'_>, result: Result<(), String>) {
        let Some(sent) = write.get(self.pending) else {
            return;
        };
        write.set(self.pending, None);
        match result {
            Ok(()) => {
                if write.with(self.draft, |current| *current == sent.text) {
                    let _ = self.composer.take_submission(write);
                }
                if let Some(choice) = sent.choice {
                    write.mutate(self.choices, |choices| choices.accept(choice));
                }
                write.set(self.feedback, String::new());
            }
            Err(error) => write.set(self.feedback, single_line(&error)),
        }
    }

    fn choice_key(self, write: &mut WriteCx<'_>, event: &KeyEvent) -> bool {
        if !event.modifiers.is_empty()
            || !matches!(event.key, Key::Up | Key::Down | Key::Space | Key::Enter)
        {
            return false;
        }
        if write.with(self.pending, Option::is_some) {
            return true;
        }
        if event.key == Key::Enter {
            if !event.repeat {
                let draft = write.get(self.draft);
                let mut staged = None;
                write.mutate(self.choices, |choices| {
                    staged = choices.stage(&draft);
                    staged.is_some()
                });
                if let Some(staged) = staged {
                    write.set(self.draft, staged);
                    write.set(self.feedback, String::new());
                    self.prepare(write);
                    write.focus(COMPOSER);
                }
            }
        } else {
            write.mutate(self.choices, |choices| {
                let Some(open) = choices.open.front_mut() else {
                    return false;
                };
                match event.key {
                    Key::Up => open.cursor = open.cursor.saturating_sub(1),
                    Key::Down => {
                        open.cursor =
                            (open.cursor + 1).min(open.choice.options.len().saturating_sub(1))
                    }
                    Key::Space if open.choice.mode == ChoiceMode::Multi && !event.repeat => {
                        if let Some(option) = open.choice.options.get(open.cursor)
                            && !open.selected.remove(&option.id)
                        {
                            open.selected.insert(option.id.clone());
                        }
                    }
                    _ => return false,
                }
                true
            });
        }
        true
    }

    fn view(
        self,
        build: &mut BuildCx<'_>,
        session: SessionId,
        records: Signal<Arc<[ProcRecord]>>,
        references: Signal<Vec<Reference>>,
        commands: Sender<Command>,
    ) -> El {
        build.watch(
            move |read| read.get(self.draft),
            move |write, draft, _| {
                if write.with(self.confirmation, |prepared| {
                    prepared.as_ref().is_some_and(|prepared| prepared != draft)
                }) {
                    write.set(self.confirmation, None);
                }
            },
        );
        let thinking = build.memo(move |read| {
            read.with(self.live, |live| live.thinking.clone().unwrap_or_default())
        });
        let composer = composer(
            build,
            self.composer,
            ComposerOptions {
                max_rows: 3,
                show_metadata: false,
                ..Default::default()
            },
            move |_, field| {
                field
                    .placeholder("Message · Enter to review")
                    .test_id(COMPOSER)
                    .autofocus()
                    .submit_on_enter()
                    .on_submit(move |write| self.prepare(write))
                    .on_key(move |write, event| {
                        if event.key != Key::Char('s') || event.modifiers != Modifiers::CTRL {
                            return false;
                        }
                        if !event.repeat {
                            self.send(write, &commands);
                        }
                        true
                    })
            },
        );
        vstack()
            .fill_width()
            .min_width(0)
            .child(
                thinking_block(build, thinking).visible_when(move |read: &mut ReadCx<'_>| {
                    read.with(self.live, |live| live.thinking.is_some())
                }),
            )
            .child(optional_line(move |read| {
                read.with(self.live, |live| live.action.clone())
            }))
            .child(optional_line(move |read| {
                read.with(self.live, |live| live.tail.clone())
            }))
            .child(optional_line(move |read| {
                let records = read.get(records);
                read.with(references, |refs| {
                    refs.iter()
                        .filter_map(|reference| {
                            let state =
                                directives::reference_status(&reference.target, session, &records)?;
                            Some(format!("{} · {state}", single_line(&reference.label)))
                        })
                        .take(2)
                        .collect::<Vec<_>>()
                        .join("  ")
                })
            }))
            .child(optional_line(move |read| read.get(self.status)))
            .child(optional_line(move |read| read.get(self.feedback)))
            .child(show(
                move |read| read.with(self.choices, |choices| !choices.open.is_empty()),
                move |_| {
                    text(move |read: &mut ReadCx<'_>| read.with(self.choices, choice_display))
                        .fill_width()
                        .min_width(0)
                        .text_overflow(TextOverflow::Ellipsis)
                        .test_id(CHOICE_PICKER)
                        .focusable()
                        .semantic_role(SemanticRole::Region)
                        .semantic_label("Choices")
                        .on_key(move |write, event| self.choice_key(write, event))
                },
            ))
            .child(optional_line(move |read| {
                read.with(self.choices, |choices| {
                    if choices.open.is_empty() {
                        choices.last_selected.clone()
                    } else {
                        String::new()
                    }
                })
            }))
            .child(
                panel(BorderStyle::LeftBar, None)
                    .child(
                        text("Ctrl+S to confirm this draft").text_overflow(TextOverflow::Ellipsis),
                    )
                    .visible_when(move |read: &mut ReadCx<'_>| {
                        let draft = read.get(self.draft);
                        read.with(self.confirmation, |prepared| {
                            prepared.as_ref() == Some(&draft)
                        })
                    }),
            )
            .child(composer)
    }
}

fn optional_line(get: impl Fn(&mut ReadCx<'_>) -> String + Copy + 'static) -> El {
    text(get)
        .min_width(0)
        .height(1)
        .text_overflow(TextOverflow::Ellipsis)
        .visible_when(move |read: &mut ReadCx<'_>| !get(read).is_empty())
}

fn choice_display(choices: &Choices) -> String {
    let Some(open) = choices.open.front() else {
        return String::new();
    };
    let mut lines = Vec::new();
    lines.push(format!(
        "{} · Tab to focus · ↑↓ / {}Enter to stage",
        open.choice
            .title
            .as_deref()
            .map(single_line)
            .unwrap_or_else(|| "Choose a reply".into()),
        if open.choice.mode == ChoiceMode::Multi {
            "Space / "
        } else {
            ""
        }
    ));
    let first = open.cursor.saturating_sub(1);
    for (index, option) in open.choice.options.iter().enumerate().skip(first).take(3) {
        let cursor = if index == open.cursor { "›" } else { " " };
        let mark = if open.choice.mode == ChoiceMode::Multi {
            if open.selected.contains(&option.id) {
                "[×] "
            } else {
                "[ ] "
            }
        } else {
            ""
        };
        lines.push(format!("{cursor} {mark}{}", single_line(&option.label)));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_host_tui::{Capabilities, TerminalEvent, testing::TestHarness};
    use octoii_core::{
        AccessMode, DriverKind, EntryId, HostId, ProcId, ProcKind, ProcState, RunId, WorkMode,
    };
    use tokio::sync::mpsc;

    fn fixture_proc() -> ProcRecord {
        ProcRecord {
            id: ProcId([1; 16]),
            instance_gen: 1,
            display_ref: "p1".into(),
            name: None,
            depth: 0,
            budget: Default::default(),
            isolation: Default::default(),
            session_id: SessionId([2; 16]),
            kind: ProcKind::Agent,
            spawned_by: None,
            host: HostId([3; 32]),
            driver: DriverKind::Builtin,
            provider_binding: None,
            account_source: Default::default(),
            access_mode: AccessMode::Full,
            work_mode: WorkMode::Execute,
            state: ProcState::Idle,
            cwd_hint: String::new(),
            created_ms: 1,
            exited_ms: None,
        }
    }

    fn harness() -> (TestHarness, Sender<Update>, Receiver<Command>) {
        let proc = fixture_proc();
        let (updates, incoming) = mpsc::channel(64);
        let (outgoing, commands) = mpsc::channel(1);
        let harness =
            TestHarness::new(options(), Capabilities::default(), (80, 24), move |build| {
                mount(build, proc, incoming, outgoing)
            })
            .unwrap();
        (harness, updates, commands)
    }

    fn advance(harness: &mut TestHarness) {
        harness.advance(Duration::from_millis(20)).unwrap();
        if harness.session().is_open() {
            harness.event(TerminalEvent::Focus(true)).unwrap();
        }
    }

    fn entry(id: &str, role: MessageRole, markdown: String) -> ProcEntry {
        ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId(id.into()),
            },
            revision: 1,
            dispatch_id: None,
            body: EntryBody::Message { role, markdown },
        }
    }

    #[test]
    fn host_drains_ordered_native_history_before_exit() {
        let (mut harness, updates, _commands) = harness();
        let long = (0..310)
            .map(|row| format!("LongHistory{row:03}\n"))
            .collect();
        assert!(
            updates
                .try_send(Update::Committed(entry("long", MessageRole::User, long)))
                .is_ok()
        );
        for row in 0..25 {
            let part = format!("FinalHistory{row:03}");
            assert!(
                updates
                    .try_send(Update::Committed(entry(
                        &part,
                        MessageRole::User,
                        part.clone()
                    )))
                    .is_ok()
            );
        }
        assert!(updates.try_send(Update::End).is_ok());
        for _ in 0..40 {
            if !harness.session().is_open() {
                break;
            }
            advance(&mut harness);
        }
        assert!(!harness.session().is_open());
        let wire = harness
            .cast()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|event| event.get(2)?.as_str().map(str::to_owned))
            .collect::<String>();
        for mode in ["\x1b[?1049h", "\x1b[?1049l", "\x1b[?1000h", "\x1b[?1006h"] {
            assert!(!wire.contains(mode));
        }
        for text in [
            "LongHistory000",
            "LongHistory309",
            "FinalHistory000",
            "FinalHistory024",
        ] {
            assert_eq!(wire.matches(text).count(), 1, "{text}");
        }
        assert!(wire.find("LongHistory309").unwrap() < wire.find("FinalHistory000").unwrap());
        assert!(wire.find("FinalHistory000").unwrap() < wire.find("FinalHistory024").unwrap());
    }

    #[test]
    fn edited_confirmation_and_failed_receipt_require_a_new_explicit_send() {
        let (mut harness, updates, mut commands) = harness();
        harness.input(b"first\r\r").unwrap();
        assert!(commands.try_recv().is_err());
        harness.input(b" edited\x13").unwrap();
        assert!(commands.try_recv().is_err());
        harness.input(b"\r\x13").unwrap();
        let Command::Send(text) = commands.try_recv().unwrap();
        assert_eq!(text, "first edited");
        assert!(
            updates
                .try_send(Update::Receipt(Err("Rejected".into())))
                .is_ok()
        );
        advance(&mut harness);
        harness.input(b"\x13").unwrap();
        assert!(commands.try_recv().is_err());
        harness.input(b"\r\x13").unwrap();
        let Command::Send(text) = commands.try_recv().unwrap();
        assert_eq!(text, "first edited");
    }

    #[test]
    fn commit_retires_its_live_tail_and_references_follow_proc_status() {
        let (mut harness, updates, _commands) = harness();
        let preview = entry("ref", MessageRole::Assistant, "PreviewTail".into());
        assert!(updates.try_send(Update::Live(vec![preview])).is_ok());
        advance(&mut harness);
        assert!(
            harness
                .snapshot()
                .unwrap()
                .plain_text()
                .contains("PreviewTail")
        );
        let committed = entry(
            "ref",
            MessageRole::Assistant,
            "DurableRef\n\n:::ref proc=p1\n:::\n".into(),
        );
        assert!(updates.try_send(Update::Committed(committed)).is_ok());
        advance(&mut harness);
        let before = harness.snapshot().unwrap().plain_text();
        assert!(!before.contains("PreviewTail"));
        assert!(before.contains("p1 · Idle"), "{before}");
        let mut running = fixture_proc();
        running.state = ProcState::Running;
        assert!(
            updates
                .try_send(Update::Procs(Arc::from([running])))
                .is_ok()
        );
        advance(&mut harness);
        let after = harness.snapshot().unwrap().plain_text();
        assert!(after.contains("p1 · Working"), "{after}");
        assert_eq!(harness.cast().matches("DurableRef").count(), 1);
    }

    #[test]
    fn choices_prefer_recent_entries_and_invalidate_revised_offers() {
        let (mut harness, updates, mut commands) = harness();
        let directive = |label: &str| {
            format!(":::choice id=reply mode=multi\n- [a] {label}\n- [b] Second\n:::\n")
        };
        for (key, label) in [("old", "Old"), ("new", "Recent")] {
            assert!(
                updates
                    .try_send(Update::Committed(entry(
                        key,
                        MessageRole::Assistant,
                        directive(label)
                    )))
                    .is_ok()
            );
        }
        advance(&mut harness);
        let window = harness.session().window();
        harness
            .session_mut()
            .app_mut()
            .update_window(window, |write| write.focus(CHOICE_PICKER))
            .unwrap();
        harness.input(b" \x1b[B \r").unwrap();
        assert!(commands.try_recv().is_err());
        assert!(
            updates
                .try_send(Update::Committed(entry(
                    "new",
                    MessageRole::Assistant,
                    directive("Revised")
                )))
                .is_ok()
        );
        advance(&mut harness);
        harness.input(b"\x13").unwrap();
        assert!(commands.try_recv().is_err());
        harness
            .session_mut()
            .app_mut()
            .update_window(window, |write| write.focus(CHOICE_PICKER))
            .unwrap();
        harness.input(b"\r\x13").unwrap();
        let Command::Send(text) = commands.try_recv().unwrap();
        assert!(text.starts_with("Choice reply: [a], [b]"));
        assert!(updates.try_send(Update::Receipt(Ok(()))).is_ok());
        advance(&mut harness);
        assert!(harness.snapshot().unwrap().plain_text().contains("Old"));
    }
}
