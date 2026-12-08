use std::{
    collections::{BTreeSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use octoii_core::{
    EntryBody, EntryKey, MessageRole, ProcAction, ProcEntry, ProcRecord, SessionId, StatusEntry,
};
use octoii_protocol::directives::{
    Choice, ChoiceMode, Reference, choice_reply, committed_choices, committed_references,
};
use tokio::sync::mpsc::{Sender, error::TrySendError};
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

use super::{
    input::Key,
    screen::{Footer, clip},
};
use crate::proc_watch::{Command, Update, clean, directives};

pub(super) const MAX_DRAFT: usize = 128 * 1024;

#[derive(Clone, Default, PartialEq, Eq)]
struct ThinkingSummary {
    elapsed: Duration,
    steps: Vec<String>,
}

fn committed_text(entry: &ProcEntry, session: SessionId, records: &[ProcRecord]) -> String {
    match &entry.body {
        EntryBody::Message {
            role: MessageRole::Assistant,
            markdown,
        } => directives::message(markdown, session, records),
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
    fn update(&mut self, entry: &EntryKey, choices: Vec<Choice>) -> bool {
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
        self.open.retain(|open| {
            open.key.entry != *entry || choices.iter().any(|choice| choice.id == open.key.id)
        });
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
                }
            } else {
                self.open.push_front(OpenChoice {
                    key,
                    choice,
                    cursor: 0,
                    selected: BTreeSet::new(),
                });
            }
        }
        staged_changed
    }

    fn accept(&mut self, staged: StagedChoice) {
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
pub(super) struct Model {
    session: SessionId,
    records: Arc<[ProcRecord]>,
    references: Vec<Reference>,
    live_entries: Vec<ProcEntry>,
    live: Live,
    thinking_since: Option<Duration>,
    draft: String,
    cursor: usize,
    confirmation: Option<String>,
    pending: Option<Sent>,
    choices: Choices,
    choice_focus: bool,
    feedback: String,
    status: String,
}

impl Model {
    pub(super) fn new(proc: ProcRecord) -> Self {
        Self {
            session: proc.session_id,
            records: Arc::from([proc]),
            references: Vec::new(),
            live_entries: Vec::new(),
            live: Live::default(),
            thinking_since: None,
            draft: String::new(),
            cursor: 0,
            confirmation: None,
            pending: None,
            choices: Choices::default(),
            choice_focus: false,
            feedback: String::new(),
            status: String::new(),
        }
    }

    pub(super) fn update(&mut self, update: Update, now: Duration) -> Option<String> {
        match update {
            Update::Committed(entry) => {
                let previous = self.live_entries.len();
                self.live_entries.retain(|live| live.key != entry.key);
                if self.live_entries.len() != previous {
                    self.update_live(now);
                }
                if let EntryBody::Message {
                    role: MessageRole::Assistant,
                    markdown,
                } = &entry.body
                {
                    let invalidated = self.choices.update(&entry.key, committed_choices(markdown));
                    if invalidated {
                        self.confirmation = None;
                    }
                    if self.choices.open.is_empty() {
                        self.choice_focus = false;
                    }
                    self.references = committed_references(markdown);
                }
                let history = committed_text(&entry, self.session, &self.records);
                return (!history.is_empty()).then_some(history);
            }
            Update::Live(entries) => {
                self.live_entries = entries;
                self.update_live(now);
            }
            Update::Status(status) => self.status = single_line(&status),
            Update::Receipt(result) => self.receipt(result),
            Update::Procs(procs) => self.records = procs,
            Update::End => {}
        }
        None
    }

    pub(super) fn key(&mut self, event: Key, commands: &Sender<Command>) -> bool {
        match event {
            Key::Quit => return false,
            Key::Eof if self.draft.is_empty() => return false,
            Key::Tab if !self.choices.open.is_empty() => self.choice_focus = !self.choice_focus,
            Key::Up | Key::Down | Key::Enter | Key::Space if self.choice_focus => {
                self.choice_key(event);
            }
            Key::Enter => self.prepare(),
            Key::Confirm if !self.choice_focus => self.send(commands),
            Key::Text(text) => {
                self.choice_focus = false;
                self.insert(&text);
            }
            Key::Space => self.insert(" "),
            Key::Left => self.cursor = self.previous(),
            Key::Right => self.cursor = self.next(),
            Key::Home => self.cursor = self.start_of_line(),
            Key::End => self.cursor = self.end_of_line(),
            Key::Up => self.move_line(false),
            Key::Down => self.move_line(true),
            Key::Backspace => self.remove(self.previous(), self.cursor),
            Key::Delete | Key::Eof => self.remove(self.cursor, self.next()),
            Key::ClearBefore => self.remove(self.start_of_line(), self.cursor),
            Key::ClearAfter => self.remove(self.cursor, self.end_of_line()),
            Key::Tab | Key::Confirm => {}
        }
        true
    }

    fn update_live(&mut self, now: Duration) {
        self.live = Live::summarize(&self.live_entries, now, &mut self.thinking_since);
    }

    fn prepare(&mut self) {
        if !self.draft.trim().is_empty() && self.pending.is_none() {
            self.confirmation = Some(self.draft.clone());
        }
    }

    fn send(&mut self, commands: &Sender<Command>) {
        if self.confirmation.as_ref() != Some(&self.draft) || self.pending.is_some() {
            return;
        }
        let choice = self
            .choices
            .staged
            .as_ref()
            .filter(|choice| choice.note(&self.draft).is_some())
            .cloned();
        match commands.try_send(Command::Send(self.draft.clone())) {
            Ok(()) => {
                self.confirmation = None;
                self.pending = Some(Sent {
                    text: self.draft.clone(),
                    choice,
                });
                self.feedback = "Sending…".into();
            }
            Err(TrySendError::Full(_)) => self.feedback = "Send queue is busy".into(),
            Err(TrySendError::Closed(_)) => self.feedback = "Process connection is closed".into(),
        }
    }

    fn receipt(&mut self, result: Result<(), String>) {
        let Some(sent) = self.pending.take() else {
            return;
        };
        match result {
            Ok(()) => {
                if self.draft == sent.text {
                    self.draft.clear();
                    self.cursor = 0;
                }
                if let Some(choice) = sent.choice {
                    self.choices.accept(choice);
                    if self.choices.open.is_empty() {
                        self.choice_focus = false;
                    }
                }
                self.feedback.clear();
            }
            Err(error) => self.feedback = single_line(&error),
        }
    }

    fn choice_key(&mut self, key: Key) {
        if self.pending.is_some() {
            return;
        }
        if key == Key::Enter {
            if let Some(staged) = self.choices.stage(&self.draft) {
                self.draft = staged;
                self.cursor = self.draft.len();
                self.feedback.clear();
                self.prepare();
                self.choice_focus = false;
            }
        } else if let Some(open) = self.choices.open.front_mut() {
            match key {
                Key::Up => open.cursor = open.cursor.saturating_sub(1),
                Key::Down => {
                    open.cursor = (open.cursor + 1).min(open.choice.options.len().saturating_sub(1))
                }
                Key::Space if open.choice.mode == ChoiceMode::Multi => {
                    if let Some(option) = open.choice.options.get(open.cursor)
                        && !open.selected.remove(&option.id)
                    {
                        open.selected.insert(option.id.clone());
                    }
                }
                _ => {}
            }
        }
    }

    fn previous(&self) -> usize {
        self.draft[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.draft[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn start_of_line(&self) -> usize {
        self.draft[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    fn end_of_line(&self) -> usize {
        self.draft[self.cursor..]
            .find('\n')
            .map_or(self.draft.len(), |at| self.cursor + at)
    }

    fn move_line(&mut self, down: bool) {
        let start = self.start_of_line();
        let end = self.end_of_line();
        let (next_start, next_end) = if down && end < self.draft.len() {
            let next_start = end + 1;
            let next_end = self.draft[next_start..]
                .find('\n')
                .map_or(self.draft.len(), |at| next_start + at);
            (next_start, next_end)
        } else if !down && start > 0 {
            let next_end = start - 1;
            let next_start = self.draft[..next_end].rfind('\n').map_or(0, |at| at + 1);
            (next_start, next_end)
        } else {
            return;
        };
        let column = self.draft[start..self.cursor].graphemes(true).count();
        self.cursor = self.draft[next_start..next_end]
            .grapheme_indices(true)
            .nth(column)
            .map_or(next_end, |(at, _)| next_start + at);
    }

    fn insert(&mut self, text: &str) {
        let available = MAX_DRAFT.saturating_sub(self.draft.len());
        let text = &text[..text.floor_char_boundary(text.len().min(available))];
        if !text.is_empty() {
            self.draft.insert_str(self.cursor, text);
            self.cursor += text.len();
            self.confirmation = None;
        }
    }

    fn remove(&mut self, from: usize, to: usize) {
        if from < to {
            self.draft.replace_range(from..to, "");
            self.cursor = from;
            self.confirmation = None;
        }
    }

    pub(super) fn footer(&self, columns: usize, max_rows: usize) -> Footer {
        let mut info = Vec::new();
        if let Some(thinking) = &self.live.thinking {
            let mut line = format!("Thinking · {}s", thinking.elapsed.as_secs());
            if let Some(step) = thinking.steps.last() {
                line.push_str(" · ");
                line.push_str(step);
            }
            info.push(line);
        }
        info.extend([self.live.action.clone(), self.live.tail.clone()]);
        info.push(
            self.references
                .iter()
                .filter_map(|reference| {
                    let state = directives::reference_status(
                        &reference.target,
                        self.session,
                        &self.records,
                    )?;
                    Some(format!("{} · {state}", single_line(&reference.label)))
                })
                .take(2)
                .collect::<Vec<_>>()
                .join("  "),
        );
        info.push(self.status.clone());
        info.push(self.feedback.clone());
        if self.choices.open.is_empty() {
            info.push(self.choices.last_selected.clone());
        } else {
            info.extend(
                choice_display(&self.choices, self.choice_focus)
                    .lines()
                    .map(str::to_owned),
            );
        }
        info.retain(|line| !line.is_empty());
        let (draft, (row, column)) = draft_rows(&self.draft, self.cursor, columns, max_rows.min(3));
        let available = max_rows.saturating_sub(draft.len());
        let confirmation = self.confirmation.as_ref() == Some(&self.draft) && available > 0;
        info.truncate(available.saturating_sub(usize::from(confirmation)));
        if confirmation {
            info.push("Ctrl+S to confirm this draft".into());
        }
        let cursor = (info.len() + row, column);
        info.extend(draft);
        let skip = info.len().saturating_sub(max_rows);
        Footer {
            rows: info
                .into_iter()
                .skip(skip)
                .map(|line| clip(&line, columns))
                .collect(),
            cursor: (cursor.0.saturating_sub(skip), cursor.1.min(columns)),
        }
    }
}

fn draft_rows(
    draft: &str,
    cursor: usize,
    columns: usize,
    max_rows: usize,
) -> (Vec<String>, (usize, usize)) {
    if draft.is_empty() {
        return (vec!["Message · Enter to review".into()], (0, 0));
    }
    let prefix = if columns >= 3 { "> " } else { "" };
    let mut rows = vec![prefix.to_owned()];
    let mut caret = (0, prefix.len());
    let mut width = prefix.len();
    for (at, glyph) in draft.grapheme_indices(true) {
        let original_len = glyph.len();
        let glyph_width = glyph.width();
        if glyph == "\n" {
            if at == cursor {
                caret = (rows.len() - 1, width);
            }
            rows.push(" ".repeat(prefix.len()));
            width = prefix.len();
            continue;
        }
        let (glyph, glyph_width) = if glyph == "\t" {
            (" ", 1)
        } else if glyph_width > columns.saturating_sub(prefix.len()) {
            ("?", 1)
        } else {
            (glyph, glyph_width)
        };
        if width + glyph_width > columns {
            rows.push(" ".repeat(prefix.len()));
            width = prefix.len();
        }
        if at <= cursor && cursor < at + original_len {
            caret = (rows.len() - 1, width);
        }
        rows.last_mut().expect("draft has a row").push_str(glyph);
        width += glyph_width;
    }
    if cursor == draft.len() {
        caret = (rows.len() - 1, width);
    }
    let start = (caret.0 + 1).saturating_sub(max_rows);
    (
        rows.into_iter().skip(start).take(max_rows).collect(),
        (caret.0 - start, caret.1),
    )
}

fn choice_display(choices: &Choices, focused: bool) -> String {
    let Some(open) = choices.open.front() else {
        return String::new();
    };
    let mut lines = Vec::new();
    let tab = if focused {
        "Tab to draft"
    } else {
        "Tab to focus"
    };
    lines.push(format!(
        "{} · {tab} · ↑↓ / {}Enter to stage",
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
