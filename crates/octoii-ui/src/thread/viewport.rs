//! One active transcript over bounded history and scoped document/extent data.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use octara::{
    model::identity::LogicalGroupKey,
    prelude::*,
    runtime::{ScopedState, graph::delta::Changes},
};
use octara_markdown::{
    CachedBlock, CachedDocument, DocumentPrefetch, Kind, StreamingDocumentStore, StreamingFilter,
};
use octoii_core::{agent::ThreadEvent, stream::AssistantItemId};
use octoii_ui_core::live::ThreadLiveHub;

use super::{
    TRANSCRIPT, bottom_pill, details, inbox, message, transcript_width, turn_changes,
    work::{Entry, EntryKey, History, ProvisionalReply, TimelineRow},
};
use crate::{
    App,
    bridge::{SharedEvents, SharedThread},
    design::{
        keyed_by,
        tokens::{READING_MAX_WIDTH, SPACE_6},
    },
};

const PREFETCH_BLOCKS: usize = 12;
const HISTORY_LEAD: f32 = 480.0;
type Entries = StateList<EntryKey, TimelineRow>;

pub(super) type BlockKey = (EntryKey, usize);

/// Extents are keyed by thread as well as block. Alternating cache handles let the outgoing
/// list save its last anchor at cleanup without overwriting the incoming list's restore point.
#[derive(Clone, Copy)]
pub(crate) struct ViewportMemory {
    caches: [ExtentCache<BlockKey>; 2],
    next: ScopedState<usize>,
    anchors: ScopedState<BTreeMap<Arc<str>, ExtentPosition<BlockKey>>>,
}

impl ViewportMemory {
    pub(crate) fn new(b: &mut BuildCx<'_>) -> Self {
        Self {
            caches: [ExtentCache::new(b), ExtentCache::new(b)],
            next: b.alloc_scoped_state(0),
            anchors: b.alloc_scoped_state(BTreeMap::new()),
        }
    }

    pub(super) fn bookmark(
        self,
        r: &mut ReadCx<'_>,
        thread: &str,
        projection: ReadSignal<SharedThread>,
    ) -> Option<u64> {
        let AnchorState::Row {
            key: (anchor, _), ..
        } = r.scoped_state(self.anchors)?.get(thread)?.anchor.as_ref()?
        else {
            return None;
        };
        match anchor.entry {
            Entry::History(seq) => Some(seq),
            Entry::Assistant(id) => r
                .with(projection, |state| state.0.as_ref()?.assistant_sequence(id))
                .or(Some(id.0)),
            _ => None,
        }
    }

    fn mount(self, b: &mut BuildCx<'_>, thread: Arc<str>) -> ExtentCache<BlockKey> {
        let cache = b.read(|r| {
            let next = r.scoped_state_mut(self.next).expect("viewport cache owner");
            let cache = self.caches[*next];
            *next = 1 - *next;
            let saved = r
                .scoped_state(self.anchors)
                .expect("viewport bookmarks")
                .get(&thread)
                .cloned();
            cache.save_position(
                r,
                saved.unwrap_or(ExtentPosition {
                    anchor: Some(AnchorState::End),
                    offset: Vec2::new(0.0, f32::MAX),
                }),
            );
            cache
        });
        b.on_cleanup(move |cx| {
            cx.read(|r| {
                let Some(position) = cache.position(r) else {
                    return;
                };
                let anchors = r
                    .scoped_state_mut(self.anchors)
                    .expect("viewport bookmarks");
                if matches!(position.anchor, Some(AnchorState::End)) {
                    anchors.remove(&thread);
                } else {
                    anchors.insert(thread, position);
                }
            })
        });
        cache
    }
}

pub(super) fn build(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    projection: ReadSignal<SharedThread>,
    memory: ViewportMemory,
) -> El {
    let thread: Arc<str> = Arc::from(id);
    let live = b.context::<ThreadLiveHub>().expect("thread live hub");
    let selection = b
        .context::<crate::selection::Selection>()
        .expect("reply selection");
    let scroll = b.signal(ScrollState::default());
    let viewport = b.signal(None::<LayoutBox>);
    let tail = b.signal(None::<LayoutBox>);
    let trim_enabled = b.signal(false);
    let following = b.memo(move |r| match (r.get(viewport), r.get(tail)) {
        (Some(port), Some(end)) => end.rect.bottom() - r.get(scroll).offset.y <= port.rect.h + 1.0,
        _ => false,
    });
    let away = b.memo(move |r| match (r.get(viewport), r.get(tail)) {
        (Some(port), Some(end)) => end.rect.bottom() - r.get(scroll).offset.y > port.rect.h + 32.0,
        (Some(_), None) => r.get(scroll).offset.y > 0.0 || r.get(projection).0.is_some(),
        _ => false,
    });
    selection.clear_on_scroll(b, id, scroll);
    paginate(b, app, &thread, projection, scroll);
    trim_on_tail(b, app, thread.clone(), following, scroll, trim_enabled);

    let cache = memory.mount(b, thread.clone());
    let theme = b.sample(app.appearance.prose_theme).theme;
    let documents = DocumentPrefetch::for_build(b, theme, crate::prose::parse_options());
    let announcement = b.signal(String::new());
    let footer = EntryKey::new(&thread, Entry::Footer);
    let entries = b.list_from([(footer, TimelineRow::Footer)]);
    sync_transcript(
        b,
        live,
        thread.clone(),
        projection,
        entries,
        &documents,
        announcement,
    );
    let rows = entries
        .read_only()
        .flat_map(b, move |row| project(row, &documents));
    let live_thread = thread.clone();
    let streaming = b.memo(move |r| live.owns(r, &live_thread) && r.get(live.has_live));
    let row_thread = thread.clone();
    let options = VirtualOptions {
        estimated_row_height: 44.0,
        ..VirtualOptions::default()
    }
    .extent_cache(cache)
    .measure_height(|key, row, _| estimate(key, row))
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
    .on_prefetch(move |b, hint| prefetch(b, app, rows, viewport, &hint.keys))
    .placeholder(|b, key, row| {
        let height = b.read(|r| r.try_with(row, |row| estimate(key, row)).unwrap_or(44.0));
        el().min_h(height).select_none().a11y_hidden()
    });
    let transcript = col()
        .test_id(TRANSCRIPT)
        .id(TRANSCRIPT)
        .label("Transcript")
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .material(MaterialToken::Solid)
        .overflow_y(Overflow::Scroll)
        .scroll_policy(ScrollPolicy {
            axes: ScrollAxes::Y,
            ..ScrollPolicy::default()
        })
        .follow_tail()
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
                        render_footer(b, app, &row_thread, projection).observe_geometry(tail)
                    }
                    Entry::LiveTools => message::live_tools(live),
                    _ => message::entry(b, app, &row_thread, key, row),
                };
                transcript_width(body, app)
            },
            |_, row| message::copy_text(row),
        ));
    col()
        .position(Position::Relative)
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(crate::selection::copy_menu(b, transcript))
        .child(
            el().size(0.0)
                .live(Live::Polite)
                .label(move |r: &mut ReadCx<'_>| r.get(announcement)),
        )
        .child(show(
            move |r| r.get(away),
            move |_| bottom_pill(app, streaming, trim_enabled),
        ))
}

fn project(row: &TimelineRow, profile: &DocumentPrefetch) -> Vec<(usize, TimelineRow)> {
    match row {
        TimelineRow::Assistant { sequence, event } => {
            let ThreadEvent::AssistantTurn(reply) = event.0.as_ref() else {
                unreachable!("assistant row has an assistant event");
            };
            let document = profile.document(&reply.text);
            let reasoning = reply
                .reasoning
                .as_deref()
                .filter(|text| !text.is_empty())
                .map(Arc::from);
            reply_rows(
                Some(*sequence),
                reasoning,
                document.blocks().len(),
                |index| document.block(index),
            )
        }
        TimelineRow::Provisional(reply) => {
            let reasoning = (!reply.reasoning.is_empty()).then(|| Arc::clone(&reply.reasoning));
            reply_rows(None, reasoning, reply.blocks.len(), |index| {
                reply.blocks.get(index).cloned()
            })
        }
        _ => vec![(0, row.clone())],
    }
}

fn reply_rows(
    sequence: Option<u64>,
    reasoning: Option<Arc<str>>,
    count: usize,
    block: impl Fn(usize) -> Option<CachedBlock>,
) -> Vec<(usize, TimelineRow)> {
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
    rows.extend((0..count).filter_map(|index| {
        let block = block(index)?;
        Some((index + 1, TimelineRow::Markdown { block, sequence }))
    }));
    rows
}

fn sync_transcript(
    b: &mut BuildCx<'_>,
    live: ThreadLiveHub,
    thread: Arc<str>,
    projection: ReadSignal<SharedThread>,
    entries: Entries,
    profile: &DocumentPrefetch,
    announcement: Signal<String>,
) {
    let mut history = History::default();
    let mut held = BTreeSet::new();
    let mut blocks = StreamingBlocks::new(profile);
    let mut text_cursor = b.read(|r| r.text_cursor(live.text_buffer));
    let source_thread = thread.clone();
    b.watch(
        move |r| {
            let (events, committed) = r.with(projection, |state| match &state.0 {
                Some(thread) => (
                    Some(SharedEvents::from(thread.as_ref())),
                    thread.live_covered_generation(),
                ),
                None => (None, None),
            });
            let active = live.assistant_item(r, &source_thread).filter(|id| committed.is_none_or(|seq| id.0 > seq));
            let tools = live.owns(r, &source_thread) && r.len(live.tools) > 0;
            let activity = active.map(|id| (id, r.text_cursor(live.text_buffer), r.text_cursor(live.reasoning_buffer)));
            (events, committed, activity, tools)
        },
        move |w, (events, committed, activity, tools), previous| {
            history.sync(w, entries, &thread, events.as_ref());
            retire_unsettled(w, entries, &thread, &mut held, *committed);

            if let Some((id, text, reasoning)) = *activity {
                let prior = previous.and_then(|(_, _, prior, _)| *prior);
                let same_item = prior.is_some_and(|(previous, _, _)| previous == id);
                let key = EntryKey::new(&thread, Entry::Assistant(id));
                let previous_count = w.with_row(entries, &key, |row| match row {
                    Some(TimelineRow::Provisional(reply)) => reply.blocks.len(),
                    _ => 0,
                });

                let patch = if !same_item || prior.is_some_and(|(_, old, _)| old != text) {
                    let appended = w.read(|r| {
                        matches!(r.text_changes(live.text_buffer, &mut text_cursor),
                            Changes::Delta(changes) if !changes.is_empty()
                                && changes.iter().all(|edit| matches!(edit, TextBufferEdit::Append(_))))
                    });
                    w.with_text(live.text_buffer, |source| {
                        blocks.update(id, source, same_item && appended, previous_count)
                    })
                } else {
                    None
                };
                let reasoning = if !same_item || prior.is_some_and(|(_, _, old)| old != reasoning) {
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
                    w.set_if_changed(announcement, block.row_text().text);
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
                w.set_if_changed(announcement, String::new());
            }

            let key = EntryKey::new(&thread, Entry::LiveTools);
            if *tools {
                if !w.with_row(entries, &key, |row| row.is_some()) {
                    let rank = w.read(|r| {
                        activity.and_then(|(id, _, _)| {
                            r.rank(entries, &EntryKey::new(&thread, Entry::Assistant(id)))
                        }).unwrap_or_else(|| r.len(entries) - 1)
                    });
                    w.insert_row(entries, rank, key, TimelineRow::LiveTools);
                }
            } else {
                w.remove_row(entries, &key);
            }
        },
    );
}

/// The live buffers may disappear or advance before verified history catches up.
/// Their provisional rows stay mounted until that history covers their item IDs.
fn retire_unsettled(
    w: &mut WriteCx<'_>,
    entries: Entries,
    thread: &Arc<str>,
    held: &mut BTreeSet<AssistantItemId>,
    committed: Option<u64>,
) {
    while let Some(id) = held
        .first()
        .copied()
        .filter(|id| committed.is_some_and(|seq| id.0 <= seq))
    {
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
    patch: Option<(usize, Vec<CachedBlock>)>,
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
    ) -> Option<(usize, Vec<CachedBlock>)> {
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
            .filter_map(|index| document.block(index))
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
        move |r| r.get(scroll).offset.y,
        move |w, offset, previous| {
            if *offset > HISTORY_LEAD {
                w.set_if_changed(near_top, false);
            } else if previous.is_some_and(|old| old > offset) {
                w.set_if_changed(near_top, true);
            }
        },
    );
    let page_thread = id.clone();
    b.watch(
        move |r| {
            if !r.get(near_top) {
                return None;
            }
            r.with(projection, |state| state.0.as_ref()?.history_before)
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
                                .and_then(|row| row.events.first_key_value().map(|(seq, _)| *seq));
                            runtime.load_older_history(&thread, cursor).await?;
                            let snapshot = runtime.reactive().snapshot();
                            let Some(row) = snapshot.threads.get(thread.as_ref()) else {
                                return Ok(());
                            };
                            let Some(next) = row.history_before.filter(|next| *next < cursor)
                            else {
                                return Ok(());
                            };
                            if row.events.first_key_value().map(|(seq, _)| *seq) != old_first {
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

fn trim_on_tail(
    b: &mut BuildCx<'_>,
    app: App,
    thread: Arc<str>,
    following: ReadSignal<bool>,
    scroll: Signal<ScrollState>,
    trim_enabled: Signal<bool>,
) {
    b.watch(
        move |r| (r.get(following), r.get(scroll).activity),
        move |w, &(tail, activity), previous| {
            // The virtual list can briefly mount its footer before a saved anchor settles.
            let scrolling = matches!(
                activity,
                ScrollActivity::DirectDrag
                    | ScrollActivity::ThumbDrag { .. }
                    | ScrollActivity::Momentum
            );
            if scrolling {
                w.set_if_changed(trim_enabled, true);
            }
            if !tail || !previous.is_some_and(|(was_tail, _)| !was_tail) || !w.get(trim_enabled) {
                return;
            }
            w.set(trim_enabled, false);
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
    let summary = turn_changes(b, app, id, projection);
    let now = details::now(b, app, id);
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
                        .map(|preview| message::optimistic(b, preview)),
                )
            },
        ))
        .child(keyed_by(
            "host-inbox",
            move |r| r.get(inbox),
            move |b, inbox| {
                col()
                    .min_w(0.0)
                    .children(inbox.iter().flat_map(|inbox| inbox.render(b)))
            },
        ))
        .child(summary)
        .child(now)
}

fn estimate(_: &BlockKey, row: &TimelineRow) -> f32 {
    match row {
        TimelineRow::Markdown { block, .. } => match &block.ast().kind {
            Kind::Heading(..) => 34.0,
            Kind::Paragraph(inline) => {
                20.0 * (inline.text.chars().count().div_ceil(88).max(1) as f32) + 8.0
            }
            Kind::Code { text, .. } => text.lines().count().max(1) as f32 * 18.0 + 43.0,
            Kind::Table { rows, .. } => (rows.len() + 1) as f32 * 34.0 + 14.0,
            Kind::Directive { .. } => 44.0,
            _ => 64.0,
        },
        TimelineRow::Event(_) => 62.0,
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
        r.get(viewport).map(|port| {
            let width = if r.get(app.appearance.theme.full_width_pages()) {
                port.rect.w
            } else {
                port.rect.w.min(READING_MAX_WIDTH)
            };
            (width - 2.0 * SPACE_6).max(0.0)
        })
    });
    let blocks: Vec<CachedBlock> = b.read(|r| {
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
                    let block = block.with_theme(&markdown_theme);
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

    use super::{super::work::EventRow, *};
    use crate::selection::ReplyItem;

    fn tree(driver: &HeadlessDriver, window: WindowId) -> &octara::Tree {
        driver.app().runtime().window(window).unwrap().tree()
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
        assert_eq!(replayed[1].source_segment(), "Second, continued");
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
                    .filter_map(|index| document.block(index))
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
            events: Arc::new(BTreeMap::new()),
            revision: 0,
        };
        driver
            .app_mut()
            .update(|w| {
                history.sync(w, entries, &thread, Some(&events));
                retire_unsettled(w, entries, &thread, &mut held, None);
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
                retire_unsettled(w, entries, &thread, &mut held, Some(item.0));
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
            Some(6),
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
                                Some(TimelineRow::Markdown { block, .. }) => Some(block),
                                _ => None,
                            })
                            .h(25.0)
                            .test_id(format!("{:?}/{part}", entry.entry))
                        },
                        |_, row| message::copy_text(row),
                    ));
                crate::selection::copy_menu(b, transcript)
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
