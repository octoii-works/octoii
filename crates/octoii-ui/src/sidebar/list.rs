pub(super) mod projection;
mod row;

use std::{
    cmp::Reverse,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use octara::{model::input::Key, prelude::*};
use octara_kit::headless::Sortable;
use octoii_core::{agent::ThreadEvent, driver::DriverBinding};
use octoii_ui_core::bridge::Attention;

use crate::{
    App,
    design::{stream::mono_meta, tokens::SIDEBAR_INSET},
};

use self::projection::{
    Activity, Projection, RowKey, RunStatus, Section, SidebarRow, SidebarSummary, project_sidebar,
};
use super::{SidebarState, filters::Projects};

const VIEWPORT: &str = "sidebar-threads";
const THREAD_ROW_HEIGHT: f32 = 32.0;
const SECONDARY_HEIGHT: f32 = 14.0;
const SECTION_HEIGHT: f32 = 28.0;
const PREVIEW_DELAY: Duration = Duration::from_millis(90);

static VIEWPORT_STYLE: CompiledStyle = CompiledStyle::new(
    [CompiledStyle::fingerprint("octoii sidebar viewport"), 0, 0],
    &[
        StyleProp::MinHeight(px(0.0)),
        StyleProp::Basis(px(0.0)),
        StyleProp::Grow(1.0),
        StyleProp::MarginTop(px(4.0)),
    ],
    &[],
    &[],
    &[],
);

#[derive(Clone, PartialEq, Eq)]
struct Preview {
    thread: String,
    token: u64,
}

#[derive(Clone, Copy)]
struct Keyboard {
    focus: Signal<Option<RowKey>>,
    preview: Signal<Option<Preview>>,
    token: Signal<u64>,
}

#[derive(Clone, Copy)]
struct Navigation {
    app: App,
    rows: ReadList<RowKey, SidebarRow>,
    state: SidebarState,
    keyboard: Keyboard,
}

impl Navigation {
    fn row(self, b: &mut BuildCx<'_>, key: &RowKey, el: El) -> El {
        self.keyboard.row(b, key, el, self.app, self.rows)
    }

    fn cancel_preview(self, w: &mut WriteCx<'_>) {
        self.keyboard.cancel_preview(w);
    }
}

impl Keyboard {
    fn new(b: &mut BuildCx<'_>) -> Self {
        Self {
            focus: b.signal(None),
            preview: b.signal(None),
            token: b.signal(0),
        }
    }

    fn cancel_preview(self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.preview, None);
    }

    fn target(
        self,
        w: &mut WriteCx<'_>,
        rows: ReadList<RowKey, SidebarRow>,
        movement: isize,
        current: Option<&str>,
    ) -> Option<RowKey> {
        let start = w
            .with(self.focus, |focus| focus.as_ref().cloned())
            .or_else(|| current.map(|id| RowKey::Thread(id.into())));
        w.read(|r| {
            let keys = r
                .keys(rows)
                .into_iter()
                .filter(|key| matches!(key, RowKey::Thread(_)))
                .collect::<Vec<_>>();
            let from = start
                .as_ref()
                .and_then(|start| keys.iter().position(|key| key == start));
            keyboard_target(keys.len(), from, movement).map(|index| keys[index].clone())
        })
    }

    fn handle(
        self,
        w: &mut WriteCx<'_>,
        app: App,
        rows: ReadList<RowKey, SidebarRow>,
        event: &KeyEvent,
    ) -> bool {
        if !event.modifiers.is_empty() {
            return false;
        }
        let movement = match event.key {
            Key::Up => -1,
            Key::Down => 1,
            Key::Char(digit @ '1'..='9') => (digit as u8 - b'0') as isize,
            _ => return false,
        };
        let current = w.get(app.layout.current);
        if let Some(target) = self.target(w, rows, movement, current.as_deref()) {
            w.reveal_row(VIEWPORT, target.clone());
            w.set_if_changed(self.focus, Some(target.clone()));
            self.cancel_preview(w);
            if let RowKey::Thread(id) = target
                && !w.get(app.layout.compact)
            {
                // The transient focus is immediate. Opening a thread from a held key
                // waits for the final repeated key to settle.
                if event.repeat {
                    let token = w.get(self.token).wrapping_add(1);
                    w.set(self.token, token);
                    let pending = Preview { thread: id, token };
                    w.set(self.preview, Some(pending.clone()));
                    w.spawn_in(
                        w.scope(),
                        "Preview sidebar thread",
                        move |task| async move {
                            task.sleep(PREVIEW_DELAY).await;
                            task.write(move |w| {
                                if w.with(self.preview, |preview| {
                                    preview.as_ref() == Some(&pending)
                                }) && w.get(app.layout.sidebar_open)
                                    && w.get_row(rows, &RowKey::Thread(pending.thread.clone()))
                                        .is_some()
                                {
                                    self.cancel_preview(w);
                                    app.select(w, &pending.thread);
                                }
                            });
                        },
                    );
                } else {
                    app.select(w, &id);
                }
            }
        }
        true
    }

    fn row(
        self,
        b: &mut BuildCx<'_>,
        key: &RowKey,
        el: El,
        app: App,
        rows: ReadList<RowKey, SidebarRow>,
    ) -> El {
        let pending = key.clone();
        let active = key.clone();
        let geometry = b.signal(None);
        let id = key.test_id();
        b.watch(
            move |r| {
                r.with(self.focus, |focus| focus.as_ref() == Some(&pending))
                    && r.get(geometry).is_some()
            },
            move |w, focus, _| {
                if *focus {
                    w.focus(&id);
                }
            },
        );
        el.observe_geometry(geometry)
            .on_focus(move |w| {
                w.set_if_changed(self.focus, Some(active.clone()));
            })
            .on_key(move |w, event| self.handle(w, app, rows, event))
    }
}

fn keyboard_target(len: usize, from: Option<usize>, movement: isize) -> Option<usize> {
    let last = len.checked_sub(1)?;
    let target = match from {
        Some(index) => index.saturating_add_signed(movement).min(last),
        None if movement < 0 => last,
        None => (movement as usize).saturating_sub(1).min(last),
    };
    Some(target)
}

#[derive(Clone, PartialEq, Eq)]
struct Observed {
    status: RunStatus,
    driver: Option<DriverBinding>,
}

pub(super) fn threads(
    b: &mut BuildCx<'_>,
    app: App,
    state: SidebarState,
    projects: ReadSignal<Projects>,
) -> (El, ReadSignal<Activity>) {
    let observed = app.data.threads.read_only().map(b, |thread| {
        let status = match Attention::derive(None, Some(thread)) {
            Attention::NeedsYou if thread.pending_approval.is_some() => RunStatus::Waiting,
            // The phase may still be waiting after resolving the opened thread's request.
            Attention::NeedsYou | Attention::Running => RunStatus::Running,
            Attention::Failed => RunStatus::Failed,
            Attention::Settled => {
                let last_turn = thread.events.values().rev().find(|event| {
                    matches!(
                        event.as_ref(),
                        ThreadEvent::UserMessage { .. } | ThreadEvent::TurnFailed { .. }
                    )
                });
                if last_turn
                    .is_some_and(|event| matches!(event.as_ref(), ThreadEvent::TurnFailed { .. }))
                {
                    RunStatus::Failed
                } else {
                    RunStatus::Quiet
                }
            }
        };
        Observed {
            status,
            driver: thread.meta.as_ref().map(|meta| meta.driver_binding.clone()),
        }
    });
    let threads = app
        .data
        .summaries
        .read_only()
        .filter_with(b, app.activity.removing, |thread, removing| {
            !removing.contains_key(&thread.id)
        })
        .map(b, SidebarSummary::from);
    let activity = b.memo(move |r| {
        let threads = r
            .keys(threads)
            .into_iter()
            .filter_map(|id| {
                Some((
                    r.get_row(threads, &id)?,
                    r.get_row(observed, &id).map(|entry| entry.status),
                ))
            })
            .collect::<Vec<_>>();
        projection::activity(threads.iter().map(|(thread, status)| (thread, *status)))
    });
    let names = b.memo(move |r| {
        r.with(projects, |projects| {
            projects
                .iter()
                .map(|(id, project)| (id.clone(), project.name.clone()))
                .collect()
        })
    });
    let stats = b.memo(move |r| {
        r.with(app.workspace_info, |diffs| {
            diffs
                .iter()
                .filter(|(_, diff)| !diff.files.is_empty())
                .map(|(id, diff)| {
                    let (_, added, removed) = crate::bridge::change_counts(diff);
                    (id.clone(), format!("+{added} −{removed}"))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        })
    });
    let rows = b.derive_list(move |r| {
        let selected = r.get(app.layout.current);
        let filter = r.get(state.filter);
        let active = r.get(state.active);
        let query = r.get(state.query);
        let pins = r.get(state.pins);
        let stats = r.get(stats);
        let local = app.local_device(r);
        let threads = r
            .keys(threads)
            .into_iter()
            .filter_map(|id| Some((r.get_row(threads, &id)?, r.get_row(observed, &id))))
            .collect::<Vec<_>>();
        let threads = r.with(app.data.catalog, |catalog| {
            threads
                .into_iter()
                .map(|(summary, observed)| {
                    let mut metadata = stats
                        .get(&summary.id)
                        .cloned()
                        .into_iter()
                        .collect::<Vec<_>>();
                    let driver = observed.as_ref().and_then(|entry| entry.driver.as_ref());
                    let host = if let Some(DriverBinding::External { instance, .. }) = driver {
                        let label = catalog
                            .harness_instances
                            .values()
                            .find(|adapter| adapter.identity == *instance)
                            .map_or_else(
                                || instance.driver.as_str().into(),
                                |adapter| adapter.name.clone(),
                            );
                        metadata.push(label);
                        Some(instance.host)
                    } else {
                        summary
                            .workspace_id
                            .as_ref()
                            .and_then(|id| catalog.workspaces.get(id)?.select_checkout(local))
                            .map(|(host, _)| host)
                    };
                    if let Some(name) = host
                        .filter(|host| *host != local)
                        .and_then(|host| catalog.devices.values().find(|device| device.id == host))
                        .map(|device| device.name.clone())
                    {
                        metadata.push(name);
                    }
                    (summary, observed.map(|entry| entry.status), metadata)
                })
                .collect::<Vec<_>>()
        });
        r.with(names, |workspaces| {
            project_sidebar(
                threads
                    .iter()
                    .map(|(summary, status, stats)| (summary, *status, stats.as_slice())),
                &Projection {
                    query: &query,
                    filter: &filter,
                    active,
                    selected: selected.as_deref(),
                    pins: &pins,
                    workspaces,
                },
            )
        })
    });
    let order = b.memo(move |r| {
        let pins = r.get(state.pins);
        let mut pinned = r
            .keys(threads)
            .into_iter()
            .filter_map(|id| {
                let row = r.get_row(threads, &id)?;
                pins.contains(&id).then_some((
                    pins.rank(&id).unwrap_or(usize::MAX),
                    Reverse(row.updated),
                    id,
                ))
            })
            .collect::<Vec<_>>();
        pinned.sort_unstable();
        pinned.into_iter().map(|(_, _, id)| id).collect::<Vec<_>>()
    });
    let keys = b.list_from([]);
    b.watch(
        move |r| r.get(order),
        move |w, order, _| {
            w.reconcile_list(keys, order.iter().cloned().map(|id| (id, ())).collect());
        },
    );
    b.watch(
        move |r| r.keys(keys),
        move |w, keys, _| {
            let expected = w.get(order);
            if *keys != expected
                && keys.len() == expected.len()
                && keys.iter().all(|key| expected.contains(key))
            {
                let mut pins = w.get(state.pins);
                pins.order = keys.clone();
                w.set(state.pins, pins);
                w.notify_module(HapticToken::Selection);
            }
        },
    );
    let sortable = Sortable::new(b, keys, DropAxis::Vertical);
    let now = clock(b);
    let navigation = Navigation {
        app,
        rows,
        state,
        keyboard: Keyboard::new(b),
    };

    let list = thread_viewport(rows, state.extent, move |_, key, projected| match key {
        RowKey::Thread(id) => row::thread_row(id, now, projected, navigation, projects, sortable),
        RowKey::Section(section) => section_heading(*section),
        RowKey::Empty => mono_meta(move |r: &mut ReadCx<'_>| {
            if r.with(state.query, |query| !query.trim().is_empty())
                || r.get(state.filter) != super::ProjectFilter::All
                || r.get(state.active)
            {
                "No threads found"
            } else {
                "No threads yet"
            }
        })
        .test_id("sidebar-empty")
        .px(SIDEBAR_INSET)
        .py(7.0),
    });
    (list, activity)
}

fn thread_viewport(
    rows: ReadList<RowKey, SidebarRow>,
    extent: ExtentCache<RowKey>,
    render: impl FnMut(&mut BuildCx<'_>, &RowKey, RowSignal<SidebarRow>) -> El + 'static,
) -> El {
    let options = VirtualOptions::default()
        .measure_height(|_, item, _| match item {
            SidebarRow::Thread { metadata, .. } if metadata.visible() => {
                THREAD_ROW_HEIGHT + SECONDARY_HEIGHT
            }
            SidebarRow::Thread { .. } => THREAD_ROW_HEIGHT,
            SidebarRow::Section | SidebarRow::Empty => SECTION_HEIGHT,
        })
        .extent_cache(extent)
        .row_label(|key| key.test_id());
    col()
        .compiled_style(&VIEWPORT_STYLE)
        .test_id(VIEWPORT)
        .contain_strict()
        .scroll_policy(ScrollPolicy {
            axes: ScrollAxes::Y,
            anchor: ScrollAnchorPolicy::MaintainFirstVisible,
            ..Default::default()
        })
        .child(virtual_each(rows, options, render))
}

fn section_heading(section: Section) -> El {
    row()
        .test_id(RowKey::Section(section).test_id())
        .h(SECTION_HEIGHT)
        .pt(6.0)
        .align(AlignItems::Center)
        .px(SIDEBAR_INSET)
        .role(Role::Heading)
        .label(section.label())
        .child(
            text(section.label())
                .text_xs()
                .text_weight(550)
                .text_color(ColorToken::TextMuted)
                .select_none(),
        )
}

fn clock(b: &mut BuildCx<'_>) -> Signal<u64> {
    let base = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default();
    let now = b.signal(base);
    b.spawn("Sidebar clock", move |task| async move {
        let start = task.now();
        let mut ticks = task.interval(Duration::from_secs(10));
        loop {
            let elapsed = ticks.tick().await.saturating_sub(start).as_millis() as u64;
            if task
                .write(|w| w.set(now, base.saturating_add(elapsed)))
                .is_none()
            {
                break;
            }
        }
    });
    now
}

#[cfg(test)]
mod tests {
    use octara::{
        Input, InteractionEvent,
        model::input::{Modifiers, WheelPhase},
    };
    use octara_inspect::HeadlessDriver;

    use super::*;

    #[test]
    fn keyboard_steps_and_numbered_jumps_follow_projected_order() {
        assert_eq!(keyboard_target(3, None, 1), Some(0));
        assert_eq!(keyboard_target(3, Some(0), 1), Some(1));
        assert_eq!(keyboard_target(3, Some(1), -1), Some(0));
        assert_eq!(keyboard_target(3, Some(0), 2), Some(2));
        assert_eq!(keyboard_target(3, Some(1), 9), Some(2));
        assert_eq!(keyboard_target(0, None, 1), None);
    }

    #[test]
    fn wheel_reaches_the_last_row_of_one_virtual_sidebar() {
        const ROWS: usize = 64;
        let mut driver = HeadlessDriver::default();
        let id = driver
            .app_mut()
            .open_window(WindowOptions::default(), |b| {
                let rows = b.list_from((0..ROWS).map(|index| {
                    (
                        RowKey::Thread(index.to_string()),
                        SidebarRow::Thread {
                            status: RunStatus::Quiet,
                            section: Section::Recent,
                            metadata: Default::default(),
                        },
                    )
                }));
                let extent = ExtentCache::new(b);
                col().w(220.0).h(180.0).child(thread_viewport(
                    rows.read_only(),
                    extent,
                    |_, key, _| {
                        row()
                            .role(Role::Button)
                            .focusable()
                            .test_id(key.test_id())
                            .h(THREAD_ROW_HEIGHT)
                            .child(text(key.test_id()))
                            .on_press(|_| {})
                    },
                ))
            })
            .unwrap();
        let port = {
            let window = driver.app().runtime().window(id).unwrap();
            let port = window.tree().test_ids(VIEWPORT)[0];
            assert!(window.tree().children(port).len() < ROWS / 2);
            assert!(window.tree().test_ids("sidebar-thread-63").is_empty());
            port
        };
        let window = driver.app().runtime().window(id).unwrap();
        let bounds = window.geometry(port).unwrap().rect;
        driver
            .dispatch(
                id,
                Input::Interaction(InteractionEvent::Wheel {
                    pos: point(bounds.x + bounds.w / 2.0, bounds.y + 5.0),
                    delta: Vec2::new(0.0, 10_000.0),
                    phase: WheelPhase::Discrete,
                    mods: Modifiers::empty(),
                }),
            )
            .unwrap();
        driver.advance_to(Duration::from_secs(1)).unwrap();
        let window = driver.app().runtime().window(id).unwrap();
        let tree = window.tree();
        let extent = tree.virtual_extent(port).unwrap().content_size.height;
        let offset = tree.scroll(port).unwrap().offset.y;
        assert!(
            (offset - (extent - bounds.h)).abs() < 0.5,
            "expected final offset {}, found {offset}",
            extent - bounds.h
        );
        let last = tree.test_ids("sidebar-thread-63")[0];
        assert!(tree.is_focusable(last));
    }
}
