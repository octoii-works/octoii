//! Native Markdown slots with entry-scoped limits and ordinary Composer replies.

mod choice;
mod visuals;

use std::{collections::BTreeSet, fmt, sync::Arc};

use octara::{prelude::*, runtime::graph::text_buf::TextBuffer};
use octara_kit::button;
use octara_markdown::{
    BlockSlot, BlockSlotRenderer, BlockSlotRendererKey, DirectiveAttrs, DocumentStore,
    ParseOptions, SlotContent, SlotId,
};
use octoii_core::{EntryKey, ProcInstance};

use crate::{
    chrome::Shell,
    model::{PeekTarget, RadarStatus},
};

use super::{
    doc::{AgentDocument, DocBlock, Target},
    scene,
};

const MAX_DIRECTIVES: usize = 8;
const MAX_BYTES: usize = 16 * 1024;

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct ChoiceKey {
    pub(super) instance: ProcInstance,
    pub(super) entry: EntryKey,
    pub(super) id: Arc<str>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum ChoiceStatus {
    Open,
    Pending,
    Selected(Vec<String>),
}

pub(super) fn choice_reply(id: &str, options: &[String], note: &str) -> String {
    let options = options
        .iter()
        .map(|option| format!("[{option}]"))
        .collect::<Vec<_>>();
    let mut reply = format!("Choice {id}: {}", options.join(", "));
    if !note.is_empty() {
        reply.push_str("\n\n");
        reply.push_str(note);
    }
    reply
}

#[derive(Default, PartialEq)]
struct DirectiveIndex {
    allowed: Vec<SlotId>,
    repeated_choices: BTreeSet<Arc<str>>,
}

impl DirectiveIndex {
    fn read(store: &DocumentStore) -> Self {
        let mut index = Self::default();
        let mut seen = BTreeSet::new();
        for slot in store.snapshot().collected.slots.iter() {
            if let SlotContent::Directive { name, attrs, .. } = &slot.content {
                if index.allowed.len() < MAX_DIRECTIVES {
                    index.allowed.push(slot.id.clone());
                }
                if name.as_ref() == "choice"
                    && let Some(id) = attribute(attrs, "id")
                    && !seen.insert(id)
                {
                    index.repeated_choices.insert(Arc::from(id));
                }
            }
        }
        index
    }

    fn allows(&self, slot: &SlotId, choice: Option<&str>) -> bool {
        self.allowed.contains(slot) && choice.is_none_or(|id| !self.repeated_choices.contains(id))
    }
}

pub(super) fn install(
    b: &mut BuildCx<'_>,
    document: AgentDocument,
    shell: Shell,
    target: Target,
    entry: EntryKey,
    buffer: TextBuffer,
    finished: ReadSignal<bool>,
) {
    let mut indexer = DocumentStore::new(true, ParseOptions::default());
    let index = b.memo(move |r| {
        let finished = r.get(finished);
        r.with_text(buffer, |source| {
            if !source.contains(":::") {
                return DirectiveIndex::default();
            }
            // Use Octara's document-order index so fenced code, nested Markdown,
            // replacements and streaming closures share its slot identities.
            indexer.update(source);
            indexer.set_finished(finished);
            DirectiveIndex::read(&indexer)
        })
    });
    b.provide_env::<BlockSlotRendererKey>(Arc::new(EntrySlots {
        document,
        shell,
        target,
        entry,
        finished,
        index,
    }));
}

#[derive(Clone)]
struct EntrySlots {
    document: AgentDocument,
    shell: Shell,
    target: Target,
    entry: EntryKey,
    finished: ReadSignal<bool>,
    index: ReadSignal<DirectiveIndex>,
}

struct Slot {
    id: SlotId,
    name: Arc<str>,
    attrs: DirectiveAttrs,
    body: ReadSignal<Arc<str>>,
    complete: ReadSignal<bool>,
}

impl BlockSlotRenderer for EntrySlots {
    fn render_slot(&self, _b: &mut BuildCx<'_>, slot: &BlockSlot) -> Option<El> {
        let BlockSlot::Directive {
            id,
            name,
            attrs,
            body,
            is_complete,
            ..
        } = slot
        else {
            return None;
        };
        let slot = Arc::new(Slot {
            id: id.clone(),
            name: name.clone(),
            attrs: attrs.clone(),
            body: *body,
            complete: *is_complete,
        });
        let renderer = self.clone();
        let source = slot.clone();
        let index = self.index;
        Some(vstack().min_width(0).child(keyed(
            move |r| {
                let full = r.get(source.body);
                let allowed = r.with(index, |index| index.allows(&source.id, source.choice_id()));
                let complete = r.get(source.complete);
                let accepted = allowed && source.valid_size(&full);
                let body = if accepted
                    && !complete
                    && source.name.as_ref() == "scene"
                    && source.has_attrs(&["title"])
                {
                    Arc::from("")
                } else if accepted && !complete && source.line_based() {
                    Arc::from(complete_lines(&full))
                } else {
                    bounded_body(full)
                };
                SlotBody {
                    body,
                    complete,
                    accepted,
                }
            },
            move |b, body| {
                if body.accepted
                    && let Some(view) = renderer.view(b, &slot, body)
                {
                    view
                } else {
                    fallback(&slot.name, &body.body)
                }
            },
        )))
    }
}

#[derive(PartialEq)]
struct SlotBody {
    body: Arc<str>,
    complete: bool,
    accepted: bool,
}

impl fmt::Display for SlotBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("directive-body")
    }
}

impl Slot {
    fn choice_id(&self) -> Option<&str> {
        (self.name.as_ref() == "choice")
            .then(|| attribute(&self.attrs, "id"))
            .flatten()
    }

    fn line_based(&self) -> bool {
        matches!(self.name.as_ref(), "metrics" | "chart" | "diff" | "choice")
    }

    fn valid_size(&self, body: &str) -> bool {
        self.attrs.iter().fold(
            self.name.len().saturating_add(body.len()),
            |bytes, (key, value)| bytes.saturating_add(key.len()).saturating_add(value.len()),
        ) <= MAX_BYTES
    }

    fn has_attrs(&self, names: &[&str]) -> bool {
        let mut seen = BTreeSet::new();
        self.attrs.iter().all(|(key, value)| {
            names.contains(&key.as_ref())
                && seen.insert(key.as_ref())
                && !value.trim().is_empty()
                && !value.chars().any(char::is_control)
        })
    }
}

impl EntrySlots {
    fn view(&self, b: &mut BuildCx<'_>, slot: &Arc<Slot>, value: &SlotBody) -> Option<El> {
        let lines = value.body.as_ref();
        let title = || attribute(&slot.attrs, "title");
        match slot.name.as_ref() {
            "metrics" if slot.has_attrs(&[]) => {
                if lines.trim().is_empty() {
                    (!value.complete).then(|| placeholder("Waiting for metrics…"))
                } else {
                    visuals::metrics(lines)
                }
            }
            "chart" if slot.has_attrs(&["kind", "title"]) => {
                let kind = attribute(&slot.attrs, "kind")?;
                if !matches!(kind, "bar" | "line" | "spark") {
                    return None;
                }
                if lines.trim().is_empty() {
                    (!value.complete).then(|| placeholder("Waiting for chart data…"))
                } else {
                    visuals::chart(kind, title(), lines)
                }
            }
            "diff" if slot.has_attrs(&["path"]) => {
                let path = attribute(&slot.attrs, "path")?;
                if lines.is_empty() {
                    return (!value.complete).then(|| placeholder("Waiting for diff…"));
                }
                valid_diff(lines, value.complete).then(|| self.diff(path, value))
            }
            "ref" if slot.has_attrs(&["proc", "block"]) && lines.trim().is_empty() => {
                self.reference(slot)
            }
            "choice" if slot.has_attrs(&["id", "mode", "title"]) => self.choice(b, slot, value),
            "scene" if slot.has_attrs(&["title"]) => {
                if !value.complete {
                    Some(placeholder("Waiting for scene…"))
                } else {
                    let view = scene::packet_view(lines)?;
                    Some(
                        vstack()
                            .test_id("directive-scene")
                            .min_width(0)
                            .child(title().map(|title| text(title.to_owned())))
                            .child(view),
                    )
                }
            }
            _ => None,
        }
    }

    fn diff(&self, path: &str, value: &SlotBody) -> El {
        let shell = self.shell;
        let target = self.target;
        let path: Arc<str> = Arc::from(path);
        let patch = value.body.clone();
        let title = button(path.to_string())
            .ghost()
            .label("Open diff in Peek")
            .test_id("directive-diff-peek")
            .disabled(!value.complete)
            .on_tap(move |w| {
                shell.open_directive_diff(
                    w,
                    target.session,
                    target.instance,
                    path.clone(),
                    patch.clone(),
                )
            });
        vstack()
            .test_id("directive-diff")
            .min_width(0)
            .child(title)
            .child(
                DocBlock::diff_content(&value.body)
                    .text_wrap(TextWrap::Words)
                    .selectable(true),
            )
    }

    fn reference(&self, slot: &Slot) -> Option<El> {
        let (target, label) = match (
            attribute(&slot.attrs, "proc"),
            attribute(&slot.attrs, "block"),
        ) {
            (Some(proc), None) => (PeekTarget::Proc(proc.parse().ok()?), proc),
            (None, Some(block)) => (PeekTarget::Block(block.parse().ok()?), block),
            _ => return None,
        };
        let label = label.to_owned();
        let shell = self.shell;
        let session = self.target.session;
        let reference = target.clone();
        let status = move |r: &mut ReadCx<'_>| shell.directive_status(r, session, &reference);
        let disabled = status.clone();
        let dot = status.clone();
        Some(
            button(move |r: &mut ReadCx<'_>| {
                format!(
                    "{label} · {}",
                    status(r).map_or("Unavailable", RadarStatus::label)
                )
            })
            .pill()
            .ghost()
            .test_id("directive-ref")
            .leading(
                text("●")
                    .foreground(move |r: &mut ReadCx<'_>| match dot(r) {
                        Some(RadarStatus::Blocked) => ColorToken::Warning,
                        Some(RadarStatus::Error) => ColorToken::Danger,
                        Some(RadarStatus::Done) => ColorToken::Success,
                        _ => ColorToken::LabelSecondary,
                    })
                    .decorative(),
            )
            .disabled(move |r: &mut ReadCx<'_>| disabled(r).is_none())
            .on_tap(move |w| shell.open_directive_reference(w, session, &target))
            .build(),
        )
    }

    fn choice(&self, b: &mut BuildCx<'_>, slot: &Arc<Slot>, value: &SlotBody) -> Option<El> {
        let id = slot.choice_id().filter(|id| valid_id(id))?;
        let mode = attribute(&slot.attrs, "mode")?;
        if !matches!(mode, "single" | "multi") {
            return None;
        }
        if value.body.trim().is_empty() {
            return (!value.complete).then(|| placeholder("Waiting for options…"));
        }
        let choice = choice::Choice::parse(mode, attribute(&slot.attrs, "title"), &value.body)?;
        let key = ChoiceKey {
            instance: self.target.instance,
            entry: self.entry.clone(),
            id: Arc::from(id),
        };
        let state_key = key.clone();
        let document = self.document;
        let shell = self.shell;
        let target = self.target;
        let finished = self.finished;
        let index = self.index;
        let slot = slot.clone();
        let status = b.memo(move |r| document.choice_status(r, &state_key));
        let enabled = b.memo(move |r| r.get(finished) && document.choice_enabled(r, target, shell));
        Some(choice.view(
            b,
            value.complete,
            enabled,
            status,
            move |w, options, note| {
                let current = w.read(|r| {
                    if !r.get(enabled)
                        || !r.get(slot.complete)
                        || !r.with(index, |index| index.allows(&slot.id, slot.choice_id()))
                    {
                        return None;
                    }
                    r.with(slot.body, |body| {
                        if !slot.valid_size(body) {
                            return None;
                        }
                        choice::Choice::parse(
                            attribute(&slot.attrs, "mode")?,
                            attribute(&slot.attrs, "title"),
                            body,
                        )
                    })
                });
                current.is_some_and(|current| current.accepts(&options))
                    && document.send_choice(w, target, shell, key.clone(), options, &note)
            },
        ))
    }
}

fn attribute<'a>(attrs: &'a DirectiveAttrs, name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find_map(|(key, value)| (key.as_ref() == name).then_some(value.as_ref()))
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn complete_lines(body: &str) -> &str {
    body.rfind(['\n', '\r']).map_or("", |end| &body[..=end])
}

fn bounded_body(body: Arc<str>) -> Arc<str> {
    if body.len() <= MAX_BYTES {
        body
    } else {
        Arc::from(&body[..body.floor_char_boundary(MAX_BYTES)])
    }
}

fn placeholder(message: &'static str) -> El {
    text(message)
        .semantic_role(SemanticRole::Status)
        .test_id("directive-pending")
}

fn fallback(name: &str, body: &str) -> El {
    vstack()
        .min_width(0)
        .test_id("directive-code")
        .semantic_role(SemanticRole::Code)
        .child(text(format!(
            ":::{}",
            &name[..name.floor_char_boundary(160)]
        )))
        .child(
            text(body.to_owned())
                .monospaced()
                .text_wrap(TextWrap::Words)
                .selectable(true),
        )
}

fn valid_diff(patch: &str, complete: bool) -> bool {
    let mut remaining = None;
    for line in patch.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            if remaining.is_some_and(|counts| counts != (0, 0)) {
                return false;
            }
            let Some((ranges, _section)) = header.split_once(" @@") else {
                return false;
            };
            let Some((old, new)) = ranges.split_once(' ') else {
                return false;
            };
            remaining = diff_count(old, '-').zip(diff_count(new, '+'));
            if remaining.is_none() {
                return false;
            }
        } else if line == "\\ No newline at end of file" && remaining.is_some() {
            continue;
        } else if let Some((old, new)) = &mut remaining
            && (*old != 0 || *new != 0)
        {
            let (from_old, from_new) = match line.as_bytes().first() {
                Some(b' ') => (1, 1),
                Some(b'-') => (1, 0),
                Some(b'+') => (0, 1),
                _ => return false,
            };
            if *old < from_old || *new < from_new {
                return false;
            }
            *old -= from_old;
            *new -= from_new;
        } else if ![
            "diff --git ",
            "index ",
            "new file mode ",
            "deleted file mode ",
            "old mode ",
            "new mode ",
            "similarity index ",
            "rename from ",
            "rename to ",
            "--- ",
            "+++ ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        {
            return false;
        }
    }
    !complete || remaining == Some((0, 0))
}

fn diff_count(range: &str, sign: char) -> Option<u64> {
    let range = range.strip_prefix(sign)?;
    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
    start.parse::<u64>().ok()?;
    count.parse().ok()
}

#[cfg(test)]
mod tests;
