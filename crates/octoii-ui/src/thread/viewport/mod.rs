//! One active transcript over bounded history and scoped document/extent data.

use std::{collections::BTreeSet, sync::Arc};

use octara::{
    model::identity::LogicalGroupKey,
    model::scroll::ScrollAnchorPolicy,
    prelude::*,
    runtime::graph::delta::{Changes, Cursor},
};
use octara_markdown::{
    CachedBlock, CachedDocument, DocumentPrefetch, Kind, StreamingDocumentStore, StreamingFilter,
};
mod memory;

pub(crate) use memory::ViewportMemory;
pub(super) use memory::anchored_disclosure;
use memory::{AnchorMode, ViewportAnchor};

use octoii_core::{
    agent::{AgentPhase, ThreadEvent},
    catalog::ThreadStatus,
    stream::AssistantItemId,
};
use octoii_ui_core::live::ThreadLiveHub;

use super::{
    TRANSCRIPT, bottom_pill, inbox, message,
    work::{
        Entry, EntryKey, EventRow, History, ProvisionalReply, SubagentRow, TimelineRow,
        subagent_status_row,
    },
};
use crate::{
    App,
    bridge::{SharedEvents, SharedThread, thread_title_text},
    design::{keyed_by, stream::LinearEntry, tokens::READING_WIDTH},
};

const PREFETCH_BLOCKS: usize = 20;
const FAST_FLING_THRESHOLD_PX_PER_SEC: f32 = 3_500.0;
const HISTORY_LEAD: f32 = 480.0;
const FOLLOW_THRESHOLD: f32 = 4.0;
const JUMP_HIDE_THRESHOLD: f32 = 4.0;
type Entries = StateList<EntryKey, TimelineRow>;

pub(super) type BlockKey = (EntryKey, usize);

pub(super) fn build(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    projection: ReadSignal<SharedThread>,
    memory: ViewportMemory,
    header_scroll_y: Signal<f32>,
) -> El {
    let thread: Arc<str> = Arc::from(id);
    let window = app.data.window_id();
    let live = b.context::<ThreadLiveHub>().expect("thread live hub");
    let selection = b
        .context::<crate::selection::Selection>()
        .expect("reply selection");
    let scroll = b.signal(ScrollState::default());
    let viewport = b.signal(None::<LayoutBox>);
    let viewport_end = b.signal(None::<LayoutBox>);
    let tail = b.signal(None::<LayoutBox>);
    let trim_enabled = b.signal(false);
    // Keep the saved row in place while the restored list measures its content.
    let initial_anchor = if b.read(|r| memory.bookmark(r, id).is_some()) {
        ViewportAnchor::HoldRow
    } else {
        ViewportAnchor::FollowScroll
    };
    let anchor = b.signal(initial_anchor);
    b.provide(AnchorMode(anchor));
    let following = b.memo(move |r| match (r.get(viewport_end), r.get(tail)) {
        (Some(port), Some(end)) => end.rect.y <= port.rect.y + FOLLOW_THRESHOLD,
        _ => false,
    });
    let after = b.memo(move |r| {
        r.with(projection, |state| {
            state.0.as_ref()?.transcript_after(window)
        })
    });
    b.watch(
        move |r| (r.get(scroll), r.get(following), r.get(after)),
        move |w, &(state, at_end, after), previous| {
            if at_end
                && after.is_none()
                && is_user_scrolling(state.activity)
                && previous.is_some_and(|(old, _, _)| old.offset.y < state.offset.y)
            {
                w.set_if_changed(anchor, ViewportAnchor::FollowScroll);
            }
        },
    );
    let near_bottom = b.memo(move |r| match (r.get(viewport_end), r.get(tail)) {
        (Some(port), Some(end)) => end.rect.y <= port.rect.y + JUMP_HIDE_THRESHOLD,
        _ => r.get(anchor) == ViewportAnchor::FollowScroll,
    });
    let away = b.memo(move |r| {
        r.get(viewport).is_some() && (!r.get(near_bottom) || r.get(after).is_some())
    });
    selection.clear_on_scroll(b, id, scroll);
    b.watch(
        move |r| r.get(scroll).offset.y > 0.5,
        move |w, &scrolled, _| {
            w.set_if_changed(header_scroll_y, if scrolled { 1.0 } else { 0.0 });
        },
    );
    paginate(b, app, &thread, projection, scroll);
    let at_tail = b.memo(move |r| r.get(following) && r.get(after).is_none());
    trim_on_tail(
        b,
        app,
        thread.clone(),
        at_tail,
        scroll,
        trim_enabled,
        anchor,
    );

    let theme = b.sample(app.appearance.prose_theme).theme;
    let documents = DocumentPrefetch::for_build(b, theme, crate::prose::parse_options());
    let announcement = b.signal(String::new());
    let entries = sync_transcript(
        b,
        live,
        app,
        thread.clone(),
        projection,
        &documents,
        announcement,
    );
    let cache = memory.mount(b, thread.clone(), entries);
    let reading_thread = thread.clone();
    b.watch(
        move |r| {
            let state = r.get(scroll);
            if !r.get(away) || !is_user_scrolling(state.activity) {
                return None;
            }
            let position = cache.position(r)?;
            memory::sequence(r, entries, &position)
        },
        move |w, sequence, _| {
            if let Some(seq) = sequence {
                w.set_if_changed(anchor, ViewportAnchor::HoldRow);
                app.runtime(w)
                    .reactive()
                    .browse_history(&reading_thread, *seq);
            }
        },
    );
    let rows = entries
        .read_only()
        .flat_map(b, move |row| project(row, &documents));
    let live_thread = thread.clone();
    let streaming = b.memo(move |r| live.owns(r, &live_thread) && r.get(live.has_live));
    let gutter = b.memo(move |r| {
        let (reading_w, min_gutter) = r.with(app.appearance.active_theme, |theme| {
            (
                theme.container_of(READING_WIDTH),
                theme.spacing_step() * 6.0,
            )
        });
        let Some(viewport) = r.get(viewport) else {
            return min_gutter;
        };
        ((viewport.rect.w - reading_w) * 0.5).max(min_gutter)
    });
    let row_thread = thread.clone();
    // Virtualization already bounds visible work to individual blocks. Mount
    // those blocks immediately and let Octara budget only offscreen prefetch.
    let options = VirtualOptions {
        estimated_row_height: 96.0,
        prefetch_viewports: 0.6,
        park_capacity: 32,
        fast_fling_threshold: FAST_FLING_THRESHOLD_PX_PER_SEC,
        ..VirtualOptions::default()
    }
    .extent_cache(cache)
    .measure_height(move |_, row, width| estimate(row, width))
    .placeholder(move |b, _, row| {
        let width = b.read(|r| r.get(viewport).map_or(768.0, |port| port.rect.w));
        let height = b.read(|r| r.with(row, |item| estimate(item, width)));
        placeholder_row(height, gutter)
    })
    .row_label(|(source, part)| format!("{:?}/{part}", source.entry))
    .logical_group(|(source, _)| {
        LogicalGroupKey(match source.entry {
            Entry::History(seq) => format!("turn-message/{seq}").into(),
            Entry::Assistant(id) => format!("assistant-item/{}", id.0).into(),
            Entry::LiveTools => "live-tools".into(),
            Entry::Footer => "transcript-footer".into(),
        })
    })
    .markdown_copy()
    .on_prefetch(move |b, hint| prefetch(b, app, rows, viewport, &hint.keys));
    let transcript = observe_bottom(col(), viewport_end)
        .test_id(TRANSCRIPT)
        .id(TRANSCRIPT)
        .label("Transcript")
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .overflow_y(Overflow::Scroll)
        .style_with(move |r, style| {
            style.scroll_policy(ScrollPolicy {
                axes: ScrollAxes::Y,
                anchor: match r.get(anchor) {
                    ViewportAnchor::FollowScroll => ScrollAnchorPolicy::FollowTail {
                        threshold_px: FOLLOW_THRESHOLD,
                    },
                    ViewportAnchor::HoldRow => ScrollAnchorPolicy::MaintainFirstVisible,
                },
                ..ScrollPolicy::default()
            })
        })
        .contain_content()
        .scroll_dismisses_keyboard(ScrollDismissesKeyboard::Interactively)
        .observe_scroll_state(scroll)
        .observe_geometry(viewport)
        .selectable(true)
        .child(virtual_each_with_copy(
            rows,
            options,
            move |b, key, row| {
                let body = match key.0.entry {
                    Entry::Footer => {
                        let thread = row_thread.clone();
                        el().child(keyed_by(
                            "transcript-footer-window",
                            move |r| r.get(after),
                            move |b, after| {
                                let Some(after) = *after else {
                                    return render_footer(b, app, &thread, projection);
                                };
                                let id = thread.clone();
                                octara_kit::button("Load newer messages")
                                    .test_id("thread-load-newer")
                                    .on_press(move |w| {
                                        w.set_if_changed(anchor, ViewportAnchor::HoldRow);
                                        let runtime = app.runtime(w);
                                        let id = id.clone();
                                        let load = async move {
                                            runtime.load_newer_history(&id, after).await
                                        };
                                        app.run(w, "Load newer messages", load, |_, ()| {});
                                    })
                                    .build()
                            },
                        ))
                    }
                    Entry::LiveTools => message::live_tools(b, app, live),
                    _ => message::entry(b, app, &row_thread, key, row),
                };
                let row = body
                    .w(rel(1.0))
                    .contain_content()
                    .style_with(move |r, style| style.px(r.get(gutter)));
                if key.0.entry == Entry::Footer {
                    observe_bottom(row, tail)
                } else {
                    row
                }
            },
            |_, row| message::copy_text(row),
        ));
    let jump_requested = b.signal(false);
    b.watch(
        move |r| {
            r.get(jump_requested)
                && r.with(projection, |state| {
                    state
                        .0
                        .as_ref()
                        .is_some_and(|thread| thread.transcript_append_revision(window).is_some())
                })
        },
        move |w, &at_recent_projection, _| {
            if at_recent_projection {
                w.set(jump_requested, false);
                w.set_if_changed(anchor, ViewportAnchor::FollowScroll);
                w.scroll_to_end(TRANSCRIPT);
            }
        },
    );
    let jump_thread = thread.clone();
    let jump = move |w: &mut WriteCx<'_>| {
        w.set_if_changed(trim_enabled, false);
        w.set_if_changed(jump_requested, true);
        let runtime = app.runtime(w);
        let id = jump_thread.clone();
        app.run(
            w,
            "Return to latest messages",
            async move { runtime.trim_history(&id).await },
            |_, ()| {},
        );
    };
    col()
        .position(Position::Relative)
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(crate::selection::copy_menu(b, app, transcript))
        .child(
            el().size(0.0)
                .live(Live::Polite)
                .label(move |r: &mut ReadCx<'_>| r.get(announcement)),
        )
        .child(
            col()
                .position(Position::Absolute)
                .left(0.0)
                .right(0.0)
                .bottom(0.0)
                .pointer_events_none()
                .child(show(
                    move |r| r.get(away),
                    move |_| bottom_pill(app, streaming, jump.clone()),
                )),
        )
}

fn observe_bottom(element: El, bottom: Signal<Option<LayoutBox>>) -> El {
    // Virtual slot measurements are local to the slot. A zero-size native
    // anchor observes the projected position after the scroll transform.
    element.overlay_part(
        Placement::RIGHT.align(Align::End).margin(0.0).fit(false),
        |_| true,
        move |_| {
            el().size(0.0)
                .a11y_hidden()
                .pointer_events_none()
                .observe_geometry(bottom)
        },
    )
}

#[derive(Clone)]
pub(super) struct MarkdownBlock {
    extent: MarkdownExtent,
    source: MarkdownSource,
}

#[derive(Clone)]
enum MarkdownSource {
    Streaming(Arc<CachedBlock>),
    Finished {
        reply: Arc<FinishedReply>,
        index: usize,
    },
}

struct FinishedReply {
    event: EventRow,
    profile: DocumentPrefetch,
}

impl FinishedReply {
    fn document(&self) -> CachedDocument {
        let ThreadEvent::AssistantTurn(reply) = self.event.0.as_ref() else {
            unreachable!("finished reply owns an assistant event");
        };
        self.profile.document(&reply.text)
    }
}

#[derive(Clone, Copy)]
enum MarkdownExtent {
    Paragraph(usize),
    Fixed(f32),
}

impl MarkdownExtent {
    fn new(kind: &Kind) -> Self {
        match kind {
            Kind::Heading(..) => Self::Fixed(34.0),
            Kind::Paragraph(inline) => Self::Paragraph(inline.text.chars().count()),
            Kind::Code { text, .. } => {
                Self::Fixed(text.lines().count().max(1) as f32 * 18.0 + 43.0)
            }
            Kind::Table { rows, .. } => Self::Fixed((rows.len() + 1) as f32 * 34.0 + 14.0),
            Kind::Directive { .. } => Self::Fixed(44.0),
            _ => Self::Fixed(64.0),
        }
    }
}

impl MarkdownBlock {
    fn streaming(block: CachedBlock) -> Self {
        Self {
            extent: MarkdownExtent::new(&block.ast().kind),
            // A stable streaming block should release the rest of its document revision.
            source: MarkdownSource::Streaming(Arc::new(block)),
        }
    }

    pub(super) fn resolve(&self) -> CachedBlock {
        match &self.source {
            MarkdownSource::Streaming(block) => block.as_ref().clone(),
            MarkdownSource::Finished { reply, index } => reply
                .document()
                .block(*index)
                .expect("block indexed from the same immutable reply"),
        }
    }

    fn height(&self, width: f32) -> f32 {
        match self.extent {
            MarkdownExtent::Paragraph(characters) => {
                let columns = (width / 8.0).max(1.0) as usize;
                20.0 * characters.div_ceil(columns).max(1) as f32 + 8.0
            }
            MarkdownExtent::Fixed(height) => height,
        }
    }
}

impl PartialEq for MarkdownBlock {
    fn eq(&self, other: &Self) -> bool {
        match (&self.source, &other.source) {
            (MarkdownSource::Streaming(a), MarkdownSource::Streaming(b)) if Arc::ptr_eq(a, b) => {
                true
            }
            (
                MarkdownSource::Finished { reply: a, index },
                MarkdownSource::Finished {
                    reply: b,
                    index: other,
                },
            ) => index == other && a.event == b.event,
            _ => self.resolve() == other.resolve(),
        }
    }
}

fn project(row: &TimelineRow, profile: &DocumentPrefetch) -> Vec<(usize, TimelineRow)> {
    match row {
        TimelineRow::Assistant { sequence, event } => {
            let ThreadEvent::AssistantTurn(reply) = event.0.as_ref() else {
                unreachable!("assistant row has an assistant event");
            };
            let source = Arc::new(FinishedReply {
                event: event.clone(),
                profile: profile.clone(),
            });
            let document = source.document();
            let reasoning = reply
                .reasoning
                .as_deref()
                .filter(|text| !text.is_empty())
                .map(Arc::from);
            reply_rows(
                Some(*sequence),
                reasoning,
                document
                    .blocks()
                    .iter()
                    .enumerate()
                    .map(|(index, block)| MarkdownBlock {
                        extent: MarkdownExtent::new(&block.kind),
                        source: MarkdownSource::Finished {
                            reply: source.clone(),
                            index,
                        },
                    }),
            )
        }
        TimelineRow::Provisional(reply) => {
            let reasoning = (!reply.reasoning.is_empty()).then(|| Arc::clone(&reply.reasoning));
            reply_rows(None, reasoning, reply.blocks.iter().cloned())
        }
        _ => vec![(0, row.clone())],
    }
}

fn reply_rows(
    sequence: Option<u64>,
    reasoning: Option<Arc<str>>,
    blocks: impl ExactSizeIterator<Item = MarkdownBlock>,
) -> Vec<(usize, TimelineRow)> {
    let count = blocks.len();
    let mut rows = Vec::with_capacity(count + usize::from(reasoning.is_some()));
    if let Some(text) = reasoning {
        rows.push((
            0,
            TimelineRow::Thought {
                text,
                sequence,
                has_text: count != 0,
            },
        ));
    }
    rows.extend(blocks.enumerate().map(|(index, block)| {
        (
            index + 1,
            TimelineRow::Markdown {
                sequence,
                block,
                last: index + 1 == count,
            },
        )
    }));
    rows
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LiveReply {
    item: AssistantItemId,
    buffer: TextBuffer,
    text: Cursor,
    reasoning: Cursor,
}

fn live_text(
    b: &mut BuildCx<'_>,
    source: TextBuffer,
    reduce_motion: ReadSignal<bool>,
) -> ReadSignal<TextBuffer> {
    let display = paced(b, source);
    let preferences = b.system_preferences();
    b.memo(move |r| {
        if r.get(reduce_motion) || r.get(preferences).reduced_motion {
            source
        } else {
            display
        }
    })
}

fn sync_transcript(
    b: &mut BuildCx<'_>,
    live: ThreadLiveHub,
    app: App,
    thread: Arc<str>,
    projection: ReadSignal<SharedThread>,
    profile: &DocumentPrefetch,
    announcement: Signal<String>,
) -> Entries {
    let footer = EntryKey::new(&thread, Entry::Footer);
    let entries = b.list_from([(footer, TimelineRow::Footer)]);
    let text = live_text(b, live.text_buffer, app.appearance.reduce_motion);
    let window = app.data.window_id();
    let mut history = History::default();
    let mut held = BTreeSet::new();
    let mut blocks = StreamingBlocks::new(profile);
    let profile = profile.clone();
    let source_thread = thread.clone();
    b.watch(
        move |r| {
            let (events, committed, historical) = r.with(projection, |state| match &state.0 {
                Some(thread) => (
                    Some(SharedEvents { events: thread.transcript_events(window).clone(), revision: thread.transcript_append_revision(window) }),
                    thread.live_covered_generation(), thread.transcript_after(window).is_some(),
                ),
                None => (None, None, false),
            });
            let active = live.assistant_item(r, &source_thread).filter(|id| !historical && committed.is_none_or(|seq| id.0 > seq));
            let tools = !historical && live.owns(r, &source_thread) && r.len(live.tools) > 0;
            let activity = active.map(|item| {
                let buffer = r.get(text);
                LiveReply {
                    item,
                    buffer,
                    text: r.text_cursor(buffer),
                    reasoning: r.text_cursor(live.reasoning_buffer),
                }
            });
            (events, committed, activity, tools, historical)
        },
        move |w, (events, committed, activity, tools, historical), previous| {
            history.sync(w, entries, &thread, events.as_ref());
            retire_unsettled(w, entries, &thread, &mut held, |id| {
                *historical || committed.is_some_and(|seq| id.0 <= seq)
            });

            if let Some(LiveReply { item: id, buffer, text, reasoning }) = *activity {
                let prior = previous
                    .and_then(|(_, _, prior, _, _)| *prior)
                    .filter(|prior| prior.item == id);
                let key = EntryKey::new(&thread, Entry::Assistant(id));
                let previous_count = w.with_row(entries, &key, |row| match row {
                    Some(TimelineRow::Provisional(reply)) => reply.blocks.len(),
                    _ => 0,
                });

                let patch = if prior.is_none_or(|prior| prior.text != text) {
                    let appended = prior.is_some_and(|prior| {
                        let mut cursor = prior.text;
                        w.read(|r| {
                            matches!(r.text_changes(buffer, &mut cursor),
                                Changes::Delta(changes) if !changes.is_empty()
                                    && changes.iter().all(|edit| matches!(edit, TextBufferEdit::Append(_))))
                        })
                    });
                    // The generation and Octara's paced mirror advance on separate watches.
                    let beginning = (prior.is_none() && buffer != live.text_buffer)
                        .then(|| w.text(live.text_buffer));
                    w.with_text(buffer, |source| {
                        if beginning.as_deref().is_some_and(|raw| !raw.starts_with(source)) {
                            return None;
                        }
                        blocks.update(id, source, appended, previous_count)
                    })
                } else {
                    None
                };
                let reasoning = if prior.is_none_or(|prior| prior.reasoning != reasoning) {
                    let previous = w.with_row(entries, &key, |row| match row {
                        Some(TimelineRow::Provisional(reply)) => Arc::clone(&reply.reasoning),
                        _ => Arc::default(),
                    });
                    w.with_text(live.reasoning_buffer, |source| {
                        (!source.is_empty() && !replayed_prefix(&previous, source)).then(|| Arc::from(source))
                    })
                } else {
                    None
                };

                if let Some((start, added)) = patch.as_ref()
                    && start + added.len() > previous_count
                    && let Some(block) = added.len().checked_sub(2).and_then(|index| added.get(index))
                {
                    w.set_if_changed(announcement, block.resolve().row_text().text);
                }
                if patch.is_some() || reasoning.is_some() {
                    if held.insert(id) {
                        let mut reply = ProvisionalReply::default();
                        update_provisional(&mut reply, patch, reasoning);
                        let rank = w.len(entries) - 1;
                        w.insert_row(entries, rank, key, TimelineRow::Provisional(reply));
                    } else {
                        w.update_row(entries, &key, |row| {
                            if let TimelineRow::Provisional(reply) = row {
                                update_provisional(reply, patch, reasoning);
                            }
                        });
                    }
                }
            } else {
                if held.is_empty() && blocks.rendered.is_some() {
                    blocks = StreamingBlocks::new(&profile);
                }
                w.set_if_changed(announcement, String::new());
            }

            let key = EntryKey::new(&thread, Entry::LiveTools);
            if *tools {
                if !w.with_row(entries, &key, |row| row.is_some()) {
                    let rank = w.read(|r| {
                        activity.and_then(|reply| {
                            r.rank(entries, &EntryKey::new(&thread, Entry::Assistant(reply.item)))
                        }).unwrap_or_else(|| r.len(entries) - 1)
                    });
                    w.insert_row(entries, rank, key, TimelineRow::LiveTools);
                }
            } else {
                w.remove_row(entries, &key);
            }
        },
    );
    entries
}

/// The live buffers may disappear or advance before verified history catches up.
/// Keep provisional rows until their durable events arrive or the reader leaves the tail.
fn retire_unsettled(
    w: &mut WriteCx<'_>,
    entries: Entries,
    thread: &Arc<str>,
    held: &mut BTreeSet<AssistantItemId>,
    covered: impl Fn(AssistantItemId) -> bool,
) {
    while let Some(id) = held.first().copied().filter(|&id| covered(id)) {
        held.pop_first();
        let key = EntryKey::new(thread, Entry::Assistant(id));
        if w.with_row(entries, &key, |row| {
            matches!(row, Some(TimelineRow::Provisional(_)))
        }) {
            w.remove_row(entries, &key);
        }
    }
}

fn update_provisional(
    reply: &mut ProvisionalReply,
    patch: Option<(usize, Vec<MarkdownBlock>)>,
    reasoning: Option<Arc<str>>,
) {
    if let Some((start, blocks)) = patch {
        reply.blocks.truncate(start);
        reply.blocks.extend(blocks);
    }
    if let Some(reasoning) = reasoning {
        reply.reasoning = reasoning;
    }
}

struct StreamingBlocks {
    store: StreamingDocumentStore,
    rendered: Option<(AssistantItemId, CachedDocument)>,
    replaying: bool,
    references: bool,
}

fn replayed_prefix(previous: &str, source: &str) -> bool {
    source.len() < previous.len() && previous.starts_with(source)
}

impl StreamingBlocks {
    fn new(profile: &DocumentPrefetch) -> Self {
        Self {
            store: profile.streaming_store(StreamingFilter::default()),
            rendered: None,
            replaying: false,
            references: false,
        }
    }

    fn update(
        &mut self,
        item: AssistantItemId,
        source: &str,
        appended: bool,
        previous_count: usize,
    ) -> Option<(usize, Vec<MarkdownBlock>)> {
        let previous = self
            .rendered
            .as_ref()
            .filter(|(id, _)| *id == item)
            .map(|(_, document)| document.source())
            .unwrap_or_default();
        let previous_bytes = previous.len();
        if source.is_empty() || replayed_prefix(previous, source) {
            self.replaying = true;
            return None;
        }
        let replaying = std::mem::take(&mut self.replaying);
        let appended =
            appended && !replaying && previous_bytes > 0 && source.len() >= previous_bytes;
        if appended {
            let split = if source.as_bytes()[previous_bytes - 1] == b']' {
                previous_bytes - 1
            } else {
                previous_bytes
            };
            self.references |= octara_markdown::may_define_link_reference(&source[split..]);
        } else {
            self.references = octara_markdown::may_define_link_reference(source);
        }
        let document = self.store.update(source, false);
        let count = document.blocks().len();
        let start = if appended && !self.references {
            previous_count.saturating_sub(1).min(count)
        } else {
            0
        };
        let blocks = (start..count)
            .filter_map(|index| document.block(index).map(MarkdownBlock::streaming))
            .collect();
        self.rendered = Some((item, document));
        Some((start, blocks))
    }
}

fn paginate(
    b: &mut BuildCx<'_>,
    app: App,
    id: &Arc<str>,
    projection: ReadSignal<SharedThread>,
    scroll: Signal<ScrollState>,
) {
    let near_top = b.signal(false);
    b.watch(
        move |r| {
            let state = r.get(scroll);
            (state.offset.y, state.activity)
        },
        move |w, &(offset, activity), previous| {
            if offset > HISTORY_LEAD {
                w.set_if_changed(near_top, false);
            } else if is_user_scrolling(activity) && previous.is_some_and(|(old, _)| *old > offset)
            {
                w.set_if_changed(near_top, true);
            }
        },
    );
    let window = app.data.window_id();
    let page_thread = id.clone();
    b.watch(
        move |r| {
            if !r.get(near_top) {
                return None;
            }
            r.with(projection, |state| {
                state.0.as_ref()?.transcript_before(window)
            })
        },
        move |w, before, _| {
            if let Some(before) = *before {
                w.set(near_top, false);
                let runtime = app.runtime(w);
                let thread = page_thread.clone();
                app.run::<(), octoii_client::Error>(
                    w,
                    "Load earlier history",
                    async move {
                        let mut cursor = before;
                        loop {
                            let old_first = runtime
                                .reactive()
                                .snapshot()
                                .threads
                                .get(thread.as_ref())
                                .and_then(|row| {
                                    row.transcript_events(window)
                                        .first_key_value()
                                        .map(|(seq, _)| *seq)
                                });
                            runtime.load_older_history(&thread, cursor).await?;
                            let snapshot = runtime.reactive().snapshot();
                            let Some(row) = snapshot.threads.get(thread.as_ref()) else {
                                return Ok(());
                            };
                            let Some(next) =
                                row.transcript_before(window).filter(|next| *next < cursor)
                            else {
                                return Ok(());
                            };
                            if row
                                .transcript_events(window)
                                .first_key_value()
                                .map(|(seq, _)| *seq)
                                != old_first
                            {
                                return Ok(());
                            }
                            cursor = next;
                        }
                    },
                    |_, ()| {},
                );
            }
        },
    );
}

fn is_user_scrolling(activity: ScrollActivity) -> bool {
    matches!(
        activity,
        ScrollActivity::DirectDrag | ScrollActivity::ThumbDrag { .. } | ScrollActivity::Momentum
    )
}

fn trim_on_tail(
    b: &mut BuildCx<'_>,
    app: App,
    thread: Arc<str>,
    following: ReadSignal<bool>,
    scroll: Signal<ScrollState>,
    trim_enabled: Signal<bool>,
    anchor: Signal<ViewportAnchor>,
) {
    b.watch(
        move |r| (r.get(following), r.get(scroll).activity),
        move |w, &(tail, activity), previous| {
            // The virtual list can briefly mount its footer before a saved anchor settles.
            if is_user_scrolling(activity) {
                w.set_if_changed(trim_enabled, true);
            }
            if !tail || !previous.is_some_and(|(was_tail, _)| !was_tail) || !w.get(trim_enabled) {
                return;
            }
            w.set(trim_enabled, false);
            w.set_if_changed(anchor, ViewportAnchor::FollowScroll);
            let runtime = app.runtime(w);
            let thread = thread.clone();
            app.run(
                w,
                "Trim transcript history",
                async move { runtime.trim_history(&thread).await },
                |_, ()| {},
            );
        },
    );
}

fn render_footer(
    b: &mut BuildCx<'_>,
    app: App,
    id: &Arc<str>,
    projection: ReadSignal<SharedThread>,
) -> El {
    let subagents = live_subagents(app, id, projection);
    let inbox_id = id.clone();
    let inbox = b.memo(move |r| inbox::HostInbox::read(r, app, &inbox_id, projection));
    let pending_id = id.clone();
    col()
        .min_h(12.0)
        .child(keyed_by(
            "optimistic-user-messages",
            move |r| {
                let received = r.get(inbox);
                let mut represented = received
                    .iter()
                    .flat_map(|inbox| inbox.own_messages())
                    .map(|item| item.message.parts.as_slice())
                    .collect::<Vec<_>>();
                r.with(app.composer.pending, |pending| {
                    pending
                        .get(pending_id.as_ref())
                        .into_iter()
                        .flatten()
                        .filter(|entry| !entry.is_queued())
                        .filter(|entry| {
                            if let Some(index) = represented
                                .iter()
                                .position(|parts| *parts == entry.preview.parts.as_ref())
                            {
                                represented.remove(index);
                                return false;
                            }
                            true
                        })
                        .map(|entry| entry.preview.clone())
                        .collect::<Vec<_>>()
                })
            },
            move |b, previews| {
                col().min_w(0.0).children(
                    previews
                        .iter()
                        .map(|preview| message::optimistic(b, app, preview)),
                )
            },
        ))
        .child(keyed_by(
            "host-inbox",
            move |r| r.get(inbox),
            move |b, inbox| {
                col()
                    .min_w(0.0)
                    .children(inbox.iter().flat_map(|inbox| inbox.render(b, app)))
            },
        ))
        .child(show(
            move |r| {
                r.with(projection, |p| {
                    p.0.as_ref().is_some_and(|t| {
                        matches!(t.phase, AgentPhase::RunningLlm | AgentPhase::RunningTools)
                    })
                })
            },
            |_| {
                col().pb(sp(3.0)).child(
                    LinearEntry::working("Working… (esc to interrupt)")
                        .test_id("thread-working-tail"),
                )
            },
        ))
        .child(subagents)
}

fn live_subagents(app: App, id: &Arc<str>, projection: ReadSignal<SharedThread>) -> View {
    let parent_id = id.clone();
    keyed_by(
        "live-subagents",
        move |r| {
            let has_delegate_calls = r.with(projection, |thread| {
                thread.0.as_ref().is_some_and(|t| {
                    t.events.values().any(|ev| match ev.as_ref() {
                        ThreadEvent::ToolCall(call) | ThreadEvent::ScriptToolCall { call, .. } => {
                            call.name == "thread.spawn"
                        }
                        _ => false,
                    })
                })
            });
            let mut rows = r.with(app.data.catalog, |catalog| {
                catalog
                    .threads
                    .values()
                    .filter(|s| {
                        !s.archived
                            && s.lineage.subagent_parent() == Some(parent_id.as_ref())
                            && (!has_delegate_calls
                                || matches!(
                                    s.status,
                                    ThreadStatus::Running | ThreadStatus::WaitingApproval
                                ))
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            });
            rows.sort_by(|left, right| left.title.cmp(&right.title));
            rows.into_iter()
                .map(|summary| SubagentRow {
                    id: Some(summary.id.clone()),
                    title: thread_title_text(Some(&summary)).to_owned(),
                    status: Some(summary.status),
                    failed: summary.status == ThreadStatus::Failed,
                    excerpt: summary.latest_excerpt.clone(),
                    context_label: summary.context_label.clone(),
                })
                .collect::<Vec<_>>()
        },
        move |b, rows| {
            if rows.is_empty() {
                return el();
            }
            if rows.len() >= 2 {
                let surface_color =
                    b.read(|r| r.with(app.appearance.active_theme, |t| t.get(ColorToken::Surface)));
                let running = rows
                    .iter()
                    .filter(|info| info.status == Some(ThreadStatus::Running))
                    .count();
                let summary = if running > 0 {
                    format!("{running} running")
                } else {
                    "settled".to_owned()
                };
                let mut tray = crate::design::delegation::SubagentGroupTray::new(
                    format!("{} subagents", rows.len()),
                    summary,
                );
                for info in rows {
                    tray = tray.worker(super::work::subagent_worker(app, info, surface_color));
                }
                tray.build().test_id("thread-subagents")
            } else {
                col()
                    .test_id("thread-subagents")
                    .min_w(0.0)
                    .gap_1()
                    .children(rows.iter().map(|info| {
                        let key = info.id.as_deref().unwrap_or("unknown");
                        subagent_status_row(b, app, format!("subagent-row-{key}"), info)
                    }))
            }
        },
    )
}

fn placeholder_row(height: f32, gutter: Memo<f32>) -> El {
    let mut slot = col()
        .w(rel(1.0))
        .h(height.max(12.0))
        .contain_content()
        .justify(JustifyContent::Center)
        .style_with(move |r, style| style.px(r.get(gutter)));
    if height >= 36.0 {
        slot = slot.child(
            el().w(rel(0.62))
                .h(12.0)
                .rounded(RadiusToken::Sm)
                .bg(ColorToken::SurfaceElevated),
        );
    }
    slot
}

fn estimate(row: &TimelineRow, viewport_width: f32) -> f32 {
    const FALLBACK_READING_WIDTH: f32 = 720.0;
    const FALLBACK_GUTTER: f32 = 24.0;
    match row {
        TimelineRow::Markdown { block, .. } => {
            let width = (viewport_width - 2.0 * FALLBACK_GUTTER).min(FALLBACK_READING_WIDTH);
            block.height(width)
        }
        TimelineRow::Event(event)
            if matches!(event.0.as_ref(), ThreadEvent::UserMessage { .. }) =>
        {
            62.0
        }
        TimelineRow::Event(_) => 42.0,
        TimelineRow::Work(_) | TimelineRow::Thought { .. } | TimelineRow::LiveTools => 42.0,
        TimelineRow::Assistant { .. } | TimelineRow::Provisional(_) => {
            unreachable!("only projected rows are virtualized")
        }
        TimelineRow::Footer => 12.0,
    }
}

#[cfg(not(target_family = "wasm"))]
fn prefetch(
    b: &mut BuildCx<'_>,
    app: App,
    rows: ReadList<BlockKey, TimelineRow>,
    viewport: Signal<Option<LayoutBox>>,
    keys: &[BlockKey],
) {
    let Some(shaper) = b.text_pre_shaper() else {
        return;
    };
    if !b.has_platform_background_workers() {
        return;
    }
    let Some((theme, base)) = b
        .window_text_defaults()
        .map(|(theme, style)| (theme.clone(), style))
    else {
        return;
    };
    let markdown_theme = b.sample(app.appearance.prose_theme).theme;
    let width = b.read(|r| {
        let (reading_w, min_gutter) = r.with(app.appearance.active_theme, |theme| {
            (
                theme.container_of(READING_WIDTH),
                theme.spacing_step() * 6.0,
            )
        });
        r.get(viewport)
            .map(|port| (port.rect.w - 2.0 * min_gutter).clamp(0.0, reading_w))
    });
    let blocks: Vec<MarkdownBlock> = b.read(|r| {
        keys.iter()
            .take(PREFETCH_BLOCKS)
            .filter_map(|key| {
                r.with_row(rows, key, |row| match row {
                    Some(TimelineRow::Markdown { block, .. }) => Some(block.clone()),
                    _ => None,
                })
            })
            .collect()
    });
    if !blocks.is_empty() {
        b.spawn("Prefetch transcript text", move |task| async move {
            task.background(move || {
                for block in blocks {
                    let block = block.resolve().with_theme(&markdown_theme);
                    block.warm_highlights();
                    for text in block.text_descriptions() {
                        shaper.pre_shape(&text.request(base, &theme, width));
                    }
                }
            })
            .await;
        });
    }
}

#[cfg(target_family = "wasm")]
fn prefetch(
    _: &mut BuildCx<'_>,
    _: App,
    _: ReadList<BlockKey, TimelineRow>,
    _: Signal<Option<LayoutBox>>,
    _: &[BlockKey],
) {
}

#[cfg(test)]
mod tests {

    use octara::{HostCommand, HostReply, Input};
    use octara_inspect::HeadlessDriver;
    use octara_markdown::{MarkdownTheme, markdown_block};
    use octoii_core::llm::LlmResponse;

    use super::*;
    use crate::selection::ReplyItem;

    fn tree(driver: &HeadlessDriver, window: WindowId) -> &octara::Tree {
        driver.app().runtime().window(window).unwrap().tree()
    }

    #[test]
    fn native_stream_paces_utf8_and_bypasses_pending_text_for_reduced_motion() {
        const START: &str = "**Start** ";

        let mut driver = HeadlessDriver::default();
        let (source, display, reduced) = driver
            .app_mut()
            .build(|b| {
                let source = b.text_buffer(START);
                let reduced = b.signal(false);
                (source, live_text(b, source, reduced.read_only()), reduced)
            })
            .unwrap();
        let visible = |driver: &mut HeadlessDriver| {
            driver
                .app_mut()
                .update(|w| {
                    let buffer = w.get(display);
                    w.text(buffer)
                })
                .unwrap()
        };
        let append = "見👋β".repeat(256);
        let complete = format!("{START}{append}");
        driver
            .app_mut()
            .update(|w| w.append_text(source, &append))
            .unwrap();
        assert_eq!(visible(&mut driver), START);

        let deadline = driver.app().runtime().next_deadline().unwrap();
        driver.advance_to(deadline).unwrap();
        let partial = visible(&mut driver);
        assert!(partial.len() > START.len() && partial.len() < complete.len());
        assert!(complete.starts_with(&partial));

        driver.app_mut().update(|w| w.set(reduced, true)).unwrap();
        assert_eq!(visible(&mut driver), complete);

        driver
            .app_mut()
            .runtime_mut()
            .set_system_preferences(SystemPreferences {
                reduced_motion: true,
                ..Default::default()
            })
            .unwrap();
        driver.app_mut().update(|w| w.set(reduced, false)).unwrap();
        assert_eq!(visible(&mut driver), complete);

        let profile = DocumentPrefetch::new(
            octara_markdown::DocumentCache::default(),
            MarkdownTheme::default(),
            crate::prose::parse_options(),
        );
        let mut blocks = StreamingBlocks::new(&profile);
        let item = AssistantItemId(1);
        let (_, shown) = blocks.update(item, &complete, false, 0).unwrap();
        driver
            .app_mut()
            .runtime_mut()
            .set_system_preferences(SystemPreferences::default())
            .unwrap();
        assert_eq!(visible(&mut driver), partial);
        assert!(blocks.update(item, &partial, false, shown.len()).is_none());

        for _ in 0..64 {
            let Some(deadline) = driver.app().runtime().next_deadline() else {
                break;
            };
            driver.advance_to(deadline).unwrap();
        }
        assert_eq!(visible(&mut driver), complete);
    }

    #[test]
    fn history_estimates_do_not_materialize_markdown_rows() {
        let cache = octara_markdown::DocumentCache::new(1, 1);
        let profile = DocumentPrefetch::new(
            cache.clone(),
            MarkdownTheme::default(),
            crate::prose::parse_options(),
        );
        let reply = LlmResponse {
            text: "見👋β\n\n```text\none\ntwo\n```\n".into(),
            ..Default::default()
        };
        let row = TimelineRow::Assistant {
            sequence: 1,
            event: EventRow(Arc::new(ThreadEvent::AssistantTurn(reply))),
        };
        let rows = project(&row, &profile);
        let rebuilt_rows = project(&row, &profile);
        let [
            (_, TimelineRow::Markdown { block: first, .. }),
            (_, TimelineRow::Markdown { block: second, .. }),
        ] = rows.as_slice()
        else {
            panic!("expected a paragraph and a code block");
        };
        assert_eq!(first.height(16.0), 48.0);
        assert_eq!(first.height(24.0), 28.0);
        assert_eq!(second.height(16.0), 79.0);
        let MarkdownSource::Finished { reply, .. } = &first.source else {
            panic!("expected a finished reply");
        };
        let ast = Arc::downgrade(&reply.document().blocks()[0]);
        profile.document("Evict the reply from the one-document cache");
        assert!(ast.upgrade().is_none());
        let parses = cache.stats().parses;
        assert!(rows == rebuilt_rows);
        assert_eq!(cache.stats().parses, parses);
        assert_eq!(first.resolve().source_segment(), "見👋β\n\n");
        assert_eq!(
            second.resolve().source_segment(),
            "```text\none\ntwo\n```\n"
        );
    }

    #[test]
    fn a_replayed_prefix_keeps_previously_rendered_markdown_blocks() {
        let profile = DocumentPrefetch::new(
            octara_markdown::DocumentCache::default(),
            MarkdownTheme::default(),
            crate::prose::parse_options(),
        );
        let item = AssistantItemId(5);
        let mut stream = StreamingBlocks::new(&profile);
        let (_, first) = stream.update(item, "First\n\nSecond", false, 0).unwrap();
        assert_eq!(first.len(), 2);
        assert!(stream.update(item, "First", false, 2).is_none());
        let (start, replayed) = stream
            .update(item, "First\n\nSecond, continued", true, 2)
            .unwrap();
        assert_eq!(start, 0);
        assert_eq!(replayed.len(), 2);
        assert_eq!(replayed[1].resolve().source_segment(), "Second, continued");
    }

    #[test]
    fn unsettled_reply_survives_disconnect_and_takes_over_the_same_blocks() {
        let mut driver = HeadlessDriver::default();
        let thread = Arc::from("thread");
        let item = AssistantItemId(4);
        let key = EntryKey::new(&thread, Entry::Assistant(item));
        let (entries, profile) = driver
            .app_mut()
            .build(|b| {
                let profile = DocumentPrefetch::for_build(
                    b,
                    MarkdownTheme::default(),
                    crate::prose::parse_options(),
                );
                let document = profile.document("Answer…\n\nAnother paragraph.");
                let blocks = (0..document.blocks().len())
                    .filter_map(|index| document.block(index).map(MarkdownBlock::streaming))
                    .collect();
                let reply = ProvisionalReply {
                    blocks,
                    ..Default::default()
                };
                let entries = b.list_from([
                    (key.clone(), TimelineRow::Provisional(reply)),
                    (EntryKey::new(&thread, Entry::Footer), TimelineRow::Footer),
                ]);
                (entries, profile)
            })
            .unwrap();
        let view_thread = Arc::clone(&thread);
        let window = driver
            .app_mut()
            .open_window(WindowOptions::default(), move |b| {
                let profile = profile.clone();
                let rows = entries
                    .read_only()
                    .flat_map(b, move |row| project(row, &profile));
                let row_thread = view_thread.clone();
                col().h(300.0).scroll_y().child(virtual_each_with_copy(
                    rows,
                    VirtualOptions::default(),
                    move |b, (entry, part), row| match entry.entry {
                        Entry::Assistant(id) => message::reply_block(
                            b,
                            &row_thread,
                            ReplyItem::Assistant(id),
                            *part,
                            row,
                        ),
                        _ => el(),
                    },
                    |_, row| message::copy_text(row),
                ))
            })
            .unwrap();
        let mut history = History::default();
        let mut held = BTreeSet::from([item]);
        let (first, second) = {
            let tree = tree(&driver, window);
            (
                tree.test_ids("live-text")[0],
                tree.test_ids("live-block-1")[0],
            )
        };
        let mut events = SharedEvents {
            events: Arc::default(),
            revision: Some(0),
        };
        driver
            .app_mut()
            .update(|w| {
                history.sync(w, entries, &thread, Some(&events));
                retire_unsettled(w, entries, &thread, &mut held, |_| false);
            })
            .unwrap();
        assert_eq!(tree(&driver, window).test_ids("live-text"), &[first]);
        assert_eq!(tree(&driver, window).test_ids("live-block-1"), &[second]);

        Arc::make_mut(&mut events.events).insert(
            5,
            Arc::new(ThreadEvent::AssistantTurn(LlmResponse {
                text: "Answer complete.\n\nAnother paragraph.".into(),
                generation: Some(item.0),
                ..Default::default()
            })),
        );
        driver
            .app_mut()
            .update(|w| {
                history.sync(w, entries, &thread, Some(&events));
                retire_unsettled(w, entries, &thread, &mut held, |id| id.0 <= item.0);
            })
            .unwrap();
        let tree = tree(&driver, window);
        assert!(held.is_empty());
        assert!(tree.test_ids("live-text").is_empty());
        assert_eq!(tree.test_ids("thread-row-5"), &[first]);
        assert_eq!(tree.test_ids("thread-block-5-2"), &[second]);
        assert_eq!(tree.test_ids("assistant-message-5").len(), 1);
    }

    #[test]
    fn terminal_generation_discards_only_covered_provisional_items() {
        use octara::runtime::ReactiveWorld;

        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let thread = Arc::from("thread");
        let mut held = BTreeSet::from([AssistantItemId(4), AssistantItemId(8)]);
        let key = |item| EntryKey::new(&thread, Entry::Assistant(item));
        let entries = world.build(scope, None).list_from(held.iter().map(|&id| {
            (
                key(id),
                TimelineRow::Provisional(ProvisionalReply::default()),
            )
        }));
        retire_unsettled(
            &mut world.write(scope, None),
            entries,
            &thread,
            &mut held,
            |id| id.0 <= 6,
        );
        assert_eq!(held, BTreeSet::from([AssistantItemId(8)]));
        assert_eq!(world.read().keys(entries), [key(AssistantItemId(8))]);
    }

    #[test]
    fn smart_copy_keeps_utf8_ranges_and_source_separators_when_blocks_unmount() {
        const PLAIN: &str = "見\n中間👋\n終わ";
        const MARKDOWN: &str = "**α見**\n\n**中間👋**\n\n\n*終わり*\n\n";

        let mut driver = HeadlessDriver::default();
        let thread = Arc::from("thread");
        let entry = |seq| EntryKey::new(&thread, Entry::History(seq));
        let key = |seq, block: usize| (entry(seq), block);
        let first = (0..39)
            .map(|i| format!("Earlier {i}\n\n"))
            .collect::<String>();
        let rest = (0..39)
            .map(|i| format!("Later {i}\n\n"))
            .collect::<String>();
        let entries = [
            (entry(1), format!("{first}**α見**")),
            (entry(2), format!("**中間👋**\n\n\n*終わり*\n\n{rest}")),
        ];
        let window = driver
            .app_mut()
            .open_window(WindowOptions::default(), move |b| {
                let profile = DocumentPrefetch::for_build(
                    b,
                    MarkdownTheme::default(),
                    crate::prose::parse_options(),
                );
                let entries = b.list_from(entries.clone().map(|(key, text)| {
                    let reply = LlmResponse {
                        text,
                        ..Default::default()
                    };
                    let event = EventRow(Arc::new(ThreadEvent::AssistantTurn(reply)));
                    (key, TimelineRow::Assistant { sequence: 0, event })
                }));
                let rows = entries
                    .read_only()
                    .flat_map(b, move |row| project(row, &profile));
                let options = VirtualOptions {
                    estimated_row_height: 25.0,
                    prefetch_viewports: 0.0,
                    ..VirtualOptions::default()
                }
                .logical_group(|(entry, _): &BlockKey| {
                    LogicalGroupKey(format!("{:?}", entry.entry).into())
                })
                .markdown_copy();
                let transcript = col()
                    .id(TRANSCRIPT)
                    .test_id(TRANSCRIPT)
                    .h(100.0)
                    .scroll_y()
                    .selectable(true)
                    .child(virtual_each_with_copy(
                        rows,
                        options,
                        |b, (entry, part), row| {
                            markdown_block(b, move |r| match r.try_get(row) {
                                Some(TimelineRow::Markdown { block, .. }) => Some(block.resolve()),
                                _ => None,
                            })
                            .h(25.0)
                            .test_id(format!("{:?}/{part}", entry.entry))
                        },
                        |_, row| message::copy_text(row),
                    ));
                crate::selection::copy_menu_with(b, transcript, |w, text| {
                    w.request_service(
                        ServiceRequest::WriteClipboard {
                            items: vec![ClipboardItem::Text(text)],
                        },
                        |_, _| {},
                    );
                })
            })
            .unwrap();

        let reveal = |driver: &mut HeadlessDriver, key| {
            driver
                .app_mut()
                .update_window(window, |w| w.reveal_row(TRANSCRIPT, key))
                .unwrap();
        };
        let text_node = |driver: &HeadlessDriver, id, value| {
            let tree = tree(driver, window);
            tree.subtree(tree.test_ids(id)[0])
                .find(|&node| {
                    tree.text(node)
                        .is_some_and(|slot| slot.text.as_ref() == value)
                })
                .unwrap()
        };
        reveal(&mut driver, key(1, 40));
        let region = tree(&driver, window).guard(tree(&driver, window).test_ids(TRANSCRIPT)[0]);
        let first = text_node(&driver, "History(1)/40", "α見");
        let last = text_node(&driver, "History(2)/2", "終わり");
        assert!(!tree(&driver, window).test_ids("History(2)/1").is_empty());
        let accessibility = |driver: &mut HeadlessDriver, target, action| {
            assert!(
                driver
                    .dispatch(
                        window,
                        Input::Host(HostReply::AccessibilityAction { target, action })
                    )
                    .unwrap()
                    .handled
            );
        };
        let assert_clipboard = |driver: &mut HeadlessDriver, expected| {
            let copied =
                driver
                    .take_host_commands()
                    .into_iter()
                    .find_map(|command| match command {
                        HostCommand::Service {
                            request: ServiceRequest::WriteClipboard { items },
                            ..
                        } => Some(items),
                        _ => None,
                    });
            let [ClipboardItem::Text(copied)] = copied.as_deref().expect("clipboard write") else {
                panic!("expected a single clipboard text item");
            };
            assert_eq!(copied, expected);
        };
        accessibility(
            &mut driver,
            region,
            A11yAction::SetTextSelection {
                anchor: TextPosition {
                    node: last,
                    offset: "終わ".len(),
                },
                focus: TextPosition {
                    node: first,
                    offset: "α".len(),
                },
            },
        );

        for scroll_away in [false, true] {
            if scroll_away {
                reveal(&mut driver, key(2, 30));
                assert!(tree(&driver, window).test_ids("History(2)/1").is_empty());
                assert_eq!(text_node(&driver, "History(1)/40", "α見"), first);
                assert_eq!(text_node(&driver, "History(2)/2", "終わり"), last);
            }
            accessibility(&mut driver, region, A11yAction::CopyTextSelection);
            assert_clipboard(&mut driver, PLAIN);

            let target = tree(&driver, window).guard(last);
            accessibility(&mut driver, target, A11yAction::ShowContextMenu);
            let menu = tree(&driver, window);
            let [markdown] = menu.test_ids("transcript-copy-markdown") else {
                panic!("the transcript menu should offer Markdown copy");
            };
            let markdown = menu.guard(*markdown);
            accessibility(&mut driver, markdown, A11yAction::Press);
            assert_clipboard(&mut driver, MARKDOWN);
            assert!(
                tree(&driver, window)
                    .test_ids("transcript-copy-menu")
                    .is_empty()
            );
        }
    }
}
