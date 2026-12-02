pub(super) mod projection;
mod row;

use std::{
    cmp::Reverse,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use octara::{model::input::Key, prelude::*};
use octara_icons as icons;
use octara_kit::headless::Sortable;
use octoii_core::{
    agent::ThreadEvent,
    catalog::{WorkspaceColor, WorkspaceMarker},
    driver::DriverBinding,
};
use octoii_ui_core::bridge::Attention;

use crate::{
    App,
    design::{
        keyed_by,
        menus::{ContextMenuAction, attach_context_menu},
        primitives::IconAction,
        stream::mono_meta,
        tokens::SIDEBAR_INSET,
        workbench::workspace_color,
    },
};

use self::projection::{
    Activity, Projection, RowKey, RunStatus, Section, SidebarRow, SidebarSummary, ThreadSignals,
    project_sidebar,
};
use super::{SidebarState, filters::Projects};

const VIEWPORT: &str = "sidebar-threads";
const THREAD_ROW_HEIGHT: f32 = 30.0;
const SECONDARY_HEIGHT: f32 = 16.0;
const SECTION_HEIGHT: f32 = 28.0;
const WORKSPACE_GROUP_GAP: f32 = 12.0;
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
                    (id.clone(), (added, removed))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        })
    });
    let rows = b.derive_list(move |r| {
        let selected = r.get(app.layout.current);
        let active = r.get(state.active);
        let grouped = r.get(state.grouped);
        let host_filter = r.get(state.host_filter);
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
            let local_key = catalog
                .devices
                .iter()
                .find(|(_, d)| d.id == local)
                .map(|(k, _)| k.clone());
            threads
                .into_iter()
                .map(|(summary, observed)| {
                    let mut signals = ThreadSignals {
                        diff: stats.get(&summary.id).copied(),
                        host_key: local_key.clone(),
                        ..Default::default()
                    };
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
                        signals.external_harness = Some(label);
                        Some(instance.host)
                    } else {
                        summary
                            .workspace_id
                            .as_ref()
                            .and_then(|id| catalog.workspaces.get(id)?.select_checkout(local))
                            .map(|(host, _)| host)
                    };
                    if let Some((key, device)) =
                        host.and_then(|host| catalog.devices.iter().find(|(_, d)| d.id == host))
                    {
                        signals.host_key = Some(key.clone());
                        if device.id != local {
                            let online = catalog.peer_paths.contains_key(key);
                            signals.remote_host = Some((device.name.clone(), online));
                        }
                    }
                    (summary, observed.map(|entry| entry.status), signals)
                })
                .collect::<Vec<_>>()
        });
        r.with(names, |workspaces| {
            project_sidebar(
                threads
                    .iter()
                    .map(|(summary, status, signals)| (summary, *status, signals)),
                &Projection {
                    query: &query,
                    active,
                    grouped,
                    host_filter: host_filter.as_deref(),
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

    let list = thread_viewport(rows, state.extent, move |b, key, projected| match key {
        RowKey::Thread(id) => row::thread_row(id, now, projected, navigation, projects, sortable),
        RowKey::Section(section) => section_heading(*section),
        RowKey::Workspace(workspace_id) => {
            workspace_heading(b, app, workspace_id.clone(), projected, projects)
        }
        RowKey::Empty => mono_meta(move |r: &mut ReadCx<'_>| {
            if r.with(state.query, |query| !query.trim().is_empty())
                || r.get(state.active)
                || r.with(state.host_filter, Option::is_some)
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
            SidebarRow::Workspace { first: false, .. } => SECTION_HEIGHT + WORKSPACE_GROUP_GAP,
            SidebarRow::Workspace { first: true, .. } | SidebarRow::Section | SidebarRow::Empty => {
                SECTION_HEIGHT
            }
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

fn workspace_heading(
    b: &mut BuildCx<'_>,
    app: App,
    workspace_id: Option<String>,
    projected: RowSignal<SidebarRow>,
    projects: ReadSignal<Projects>,
) -> El {
    const GROUP: &str = "sidebar-workspace-header";
    let test_id = RowKey::Workspace(workspace_id.clone()).test_id();
    let icon_ws = workspace_id.clone();
    let label_ws = workspace_id.clone();
    let new_ws = workspace_id.clone();

    let leading = keyed_by(
        "sidebar-ws-icon",
        move |r| {
            icon_ws.as_ref().map(|id| {
                r.with(projects, |p| {
                    p.get(id)
                        .map(|proj| (proj.emoji.clone(), proj.color))
                        .unwrap_or_default()
                })
            })
        },
        |_, marker| {
            row()
                .w(14.0)
                .h(14.0)
                .shrink(0.0)
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .a11y_hidden()
                .child(match marker {
                    None => icon(icons::USER_CIRCLE.into())
                        .size(13.0)
                        .text_color(ColorToken::TextSubtle),
                    Some((Some(emoji), _)) => text(emoji.clone()).text_size(12.0),
                    Some((None, Some(color))) => icon(icons::FOLDER.into())
                        .size(13.0)
                        .text_color(workspace_color(*color)),
                    Some((None, None)) => icon(icons::FOLDER.into())
                        .size(13.0)
                        .text_color(ColorToken::TextMuted),
                })
        },
    );

    let host_badge = keyed_by(
        "sidebar-ws-host",
        move |r| {
            r.try_with(projected, |row| match row {
                SidebarRow::Workspace { host_tag, .. } => host_tag.clone(),
                _ => None,
            })
            .flatten()
        },
        |_, tag| {
            let Some(tag) = tag else {
                return el();
            };
            row()
                .h(16.0)
                .px(5.0)
                .shrink(0.0)
                .align(AlignItems::Center)
                .rounded(4.0)
                .bg(ColorToken::SurfaceHover.alpha(0.6))
                .child(mono_meta(tag.clone()).text_color(ColorToken::TextSubtle))
        },
    );

    let plus_test_id = match &workspace_id {
        Some(id) => format!("sidebar-workspace-new-{id}"),
        None => "sidebar-workspace-new-personal".into(),
    };
    let plus = IconAction::ghost(icons::PLUS, "New thread in workspace")
        .size(20.0)
        .icon_size(11.5)
        .test_id(plus_test_id)
        .on_press(move |w| match &new_ws {
            Some(id) => app.begin_new_in(w, id.clone()),
            None => {
                app.begin_new(w);
                w.set(app.composer.workspace, None);
            }
        })
        .build()
        .opacity(0.0)
        .when(When::GroupHover(GROUP), |s| s.opacity(1.0));

    let header = row()
        .group(GROUP)
        .test_id(test_id)
        .w(rel(1.0))
        .min_w(0.0)
        .px(SIDEBAR_INSET)
        .gap(6.0)
        .align(AlignItems::Center)
        .role(Role::Heading)
        .style_with(move |r, style| {
            let first = r
                .try_with(projected, |row| {
                    matches!(row, SidebarRow::Workspace { first: true, .. })
                })
                .unwrap_or(true);
            if first {
                style.h(SECTION_HEIGHT).pt(4.0)
            } else {
                style
                    .h(SECTION_HEIGHT + WORKSPACE_GROUP_GAP)
                    .pt(WORKSPACE_GROUP_GAP + 4.0)
            }
        })
        .child(leading)
        .child(
            text(move |r: &mut ReadCx<'_>| match &label_ws {
                None => "Personal".to_owned(),
                Some(id) => r.with(projects, |p| {
                    p.get(id)
                        .map_or_else(|| id.clone(), |proj| proj.name.clone())
                }),
            })
            .text_size(11.5)
            .text_weight(600)
            .text_color(ColorToken::TextMuted)
            .grow(1.0)
            .min_w(0.0)
            .max_lines(1)
            .text_overflow(TextOverflow::Ellipsis)
            .select_none(),
        )
        .child(host_badge)
        .child(plus);

    let Some(ws_id) = workspace_id else {
        return header;
    };
    let menu_id = format!("sidebar-workspace-menu-{ws_id}");
    attach_context_menu(b, menu_id, "Workspace appearance", header, move |w, _| {
        let current = w.read(|r| r.with(projects, |p| p.get(&ws_id).cloned()));
        let current_color = current.as_ref().and_then(|p| p.color);
        let current_emoji = current
            .as_ref()
            .and_then(|p| p.emoji.clone())
            .unwrap_or_default();
        let mut actions = Vec::new();
        for (action_id, emoji, label) in [
            ("ws-emoji-octo", "🐙", "Icon: 🐙"),
            ("ws-emoji-rocket", "🚀", "Icon: 🚀"),
            ("ws-emoji-lab", "🧪", "Icon: 🧪"),
            ("ws-emoji-pkg", "📦", "Icon: 📦"),
            ("ws-emoji-gear", "⚙️", "Icon: ⚙️"),
            ("ws-emoji-lock", "🔒", "Icon: 🔒"),
            ("ws-emoji-clear", "", "Folder icon (no emoji)"),
        ] {
            let id = ws_id.clone();
            actions.push(ContextMenuAction::new(action_id, label, move |w| {
                if let Ok(marker) = WorkspaceMarker::new(emoji, current_color) {
                    let runtime = app.runtime(w);
                    let id = id.clone();
                    app.run(
                        w,
                        "Update workspace icon",
                        async move { runtime.set_workspace_marker(&id, marker).await },
                        |_, ()| {},
                    );
                }
            }));
        }
        for (action_id, label, color) in [
            ("ws-color-rose", "Color: Rose", WorkspaceColor::Rose),
            ("ws-color-amber", "Color: Amber", WorkspaceColor::Amber),
            ("ws-color-olive", "Color: Olive", WorkspaceColor::Olive),
            ("ws-color-sage", "Color: Sage", WorkspaceColor::Sage),
            ("ws-color-teal", "Color: Teal", WorkspaceColor::Teal),
            ("ws-color-blue", "Color: Blue", WorkspaceColor::Blue),
            ("ws-color-violet", "Color: Violet", WorkspaceColor::Violet),
            ("ws-color-slate", "Color: Slate", WorkspaceColor::Slate),
        ] {
            let id = ws_id.clone();
            let emoji_str = current_emoji.clone();
            actions.push(ContextMenuAction::new(action_id, label, move |w| {
                if let Ok(marker) = WorkspaceMarker::new(&emoji_str, Some(color)) {
                    let runtime = app.runtime(w);
                    let id = id.clone();
                    app.run(
                        w,
                        "Update workspace color",
                        async move { runtime.set_workspace_marker(&id, marker).await },
                        |_, ()| {},
                    );
                }
            }));
        }
        actions
    })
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
                            is_fork: false,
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
