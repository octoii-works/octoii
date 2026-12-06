//! Native Markdown slots with entry-scoped limits and ordinary Composer replies.

mod choice;
mod visuals;

use std::{fmt, sync::Arc};

use octara::{prelude::*, runtime::graph::text_buf::TextBuffer};
use octara_kit::button;
use octara_markdown::{BlockSlot, BlockSlotRenderer, BlockSlotRendererKey, DirectiveAttrs, SlotId};
use octoii_core::{EntryKey, ProcInstance};

use crate::{
    chrome::Shell,
    directives::{Choice, Diff, Directive, DirectiveIndex, Reference},
    model::RadarStatus,
};

use super::doc::{AgentDocument, DocBlock, Target};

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

pub(super) fn install(
    b: &mut BuildCx<'_>,
    document: AgentDocument,
    shell: Shell,
    target: Target,
    entry: EntryKey,
    buffer: TextBuffer,
    finished: ReadSignal<bool>,
) {
    let index = b.memo_with(DirectiveIndex::new(), move |r, index| {
        let finished = r.get(finished);
        r.with_text(buffer, |source| index.update(source, finished))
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
            move |r| SlotBody(source.parse(r, index)),
            move |b, body| renderer.view(b, &slot, &body.0),
        )))
    }
}

#[derive(PartialEq)]
struct SlotBody(Directive);

impl fmt::Display for SlotBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("directive-body")
    }
}

impl Slot {
    fn parse(&self, r: &mut ReadCx<'_>, index: ReadSignal<DirectiveIndex>) -> Directive {
        let body = r.get(self.body);
        let complete = r.get(self.complete);
        r.with(index, |index| {
            index.parse_slot(&self.id, &self.name, &self.attrs, &body, complete)
        })
    }
}

impl EntrySlots {
    fn view(&self, b: &mut BuildCx<'_>, slot: &Arc<Slot>, value: &Directive) -> El {
        match value {
            Directive::Metrics(metrics) => visuals::metrics(metrics),
            Directive::Chart(chart) => visuals::chart(chart),
            Directive::Diff(diff) => self.diff(diff),
            Directive::Ref(reference) => self.reference(b, reference),
            Directive::Choice(choice) => self.choice(b, slot, choice),
            Directive::Scene(scene) => scene
                .decoded
                .clone()
                .into_view::<fn(&mut WriteCx<'_>)>(|_| None)
                .map_or_else(
                    |_| fallback("scene", scene.packet()),
                    |view| {
                        vstack()
                            .test_id("directive-scene")
                            .min_width(0)
                            .child(scene.title.as_ref().map(|title| text(title.clone())))
                            .child(view)
                    },
                ),
            Directive::Pending(message) => placeholder(message),
            Directive::Code { name, body } => fallback(name, body),
        }
    }

    fn diff(&self, value: &Diff) -> El {
        let shell = self.shell;
        let target = self.target;
        let path: Arc<str> = Arc::from(value.path.as_str());
        let patch: Arc<str> = Arc::from(value.patch.as_str());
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
                DocBlock::diff_content(&value.patch)
                    .text_wrap(TextWrap::Words)
                    .selectable(true),
            )
    }

    fn reference(&self, b: &mut BuildCx<'_>, value: &Reference) -> El {
        let label = value.label.clone();
        let target = value.target.clone();
        let shell = self.shell;
        let session = self.target.session;
        let block = match target {
            crate::model::PeekTarget::Block(block) if block.session_id == session => Some(block),
            _ => None,
        };
        let finished = self.finished;
        let evidence = b.memo(move |r| {
            let block = block?;
            if !r.get(finished) {
                return None;
            }
            shell
                .browser_evidence(r, block)
                .map(|record| crate::chrome::browser_target_label(&record.target))
        });
        let reference = target.clone();
        let status = move |r: &mut ReadCx<'_>| shell.directive_status(r, session, &reference);
        let disabled = status.clone();
        let dot = status.clone();
        button(move |r: &mut ReadCx<'_>| {
            if let Some(address) = r.get(evidence) {
                return format!("Open in browser · {address}");
            }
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
                .foreground(move |r: &mut ReadCx<'_>| {
                    if r.with(evidence, Option::is_some) {
                        return ColorToken::Success;
                    }
                    match dot(r) {
                        Some(RadarStatus::Blocked) => ColorToken::Warning,
                        Some(RadarStatus::Error) => ColorToken::Danger,
                        Some(RadarStatus::Done) => ColorToken::Success,
                        _ => ColorToken::LabelSecondary,
                    }
                })
                .decorative(),
        )
        .disabled(move |r: &mut ReadCx<'_>| {
            r.with(evidence, Option::is_none) && disabled(r).is_none()
        })
        .on_tap(move |w| {
            if let Some(block) = block
                && w.with(evidence, Option::is_some)
            {
                shell.open_browser_evidence(w, block);
            } else {
                shell.open_directive_reference(w, session, &target);
            }
        })
        .build()
    }

    fn choice(&self, b: &mut BuildCx<'_>, slot: &Arc<Slot>, choice: &Choice) -> El {
        let key = ChoiceKey {
            instance: self.target.instance,
            entry: self.entry.clone(),
            id: Arc::from(choice.id.as_str()),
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
        choice::view(b, choice, enabled, status, move |w, options, note| {
            let valid = w.read(|r| {
                r.get(enabled)
                    && matches!(slot.parse(r, index), Directive::Choice(current)
                        if current.id == key.id.as_ref() && current.accepts(&options))
            });
            valid && document.send_choice(w, target, shell, key.clone(), options, &note)
        })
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
        .child(text(format!(":::{name}")))
        .child(
            text(body.to_owned())
                .monospaced()
                .text_wrap(TextWrap::Words)
                .selectable(true),
        )
}

#[cfg(test)]
mod tests;
