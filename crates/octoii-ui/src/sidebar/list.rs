pub(super) mod projection;
mod row;

use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use octara::{model::input::Key, prelude::*};
use octara_icons as icons;
use octara_kit::{PopupOptions, icon_button, popover};
use octoii_ui_core::bridge::Attention;

use crate::{
    App, Section, WorkspaceDestination,
    design::{
        controls::{nav_row, quiet_text},
        tokens::{NAV_ROW_HEIGHT, THREAD_ROW_HEIGHT},
        workbench::{ActionGlyph, HAIRLINE, telemetry},
    },
};

use self::projection::{
    Connector, Folder, Locations, Observed, Projection, RowKey, SidebarRow, SidebarSummary,
    WorkspaceLocation, catalog_hosts, project_sidebar,
};
use super::{ProjectNames, SidebarState};

const VIEWPORT: &str = "sidebar-threads";
const ROW_GAP: f32 = 2.0;
const BRANCH_WIDTH: f32 = 8.0;
const PREVIEW_DELAY: Duration = Duration::from_millis(90);

static VIEWPORT_STYLE: CompiledStyle = CompiledStyle::new(
    [CompiledStyle::fingerprint("octoii sidebar viewport"), 0, 0],
    &[
        StyleProp::MinHeight(px(0.0)),
        StyleProp::Basis(px(0.0)),
        StyleProp::Grow(1.0),
        StyleProp::MarginTop(px(6.0)),
    ],
    &[],
    &[],
    &[],
);

static GROUP_STYLE: CompiledStyle = CompiledStyle::new(
    [
        CompiledStyle::fingerprint("octoii sidebar group layout"),
        0,
        0,
    ],
    &[StyleProp::MinWidth(px(0.0))],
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
    expanded: Signal<HashMap<RowKey, bool>>,
    keyboard: Keyboard,
}

impl Navigation {
    fn row(self, b: &mut BuildCx<'_>, key: &RowKey, el: El) -> El {
        self.keyboard
            .row(b, key, el, self.app, self.rows, self.expanded)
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
            let len = r.len(rows);
            let last = len.checked_sub(1)?;
            if r.row(rows, last) == Some(RowKey::Empty) {
                return None;
            }
            let from = start.as_ref().and_then(|start| r.rank(rows, start));
            let index = keyboard_target(len, from, movement)?;
            r.row(rows, index)
        })
    }

    fn handle(
        self,
        w: &mut WriteCx<'_>,
        app: App,
        rows: ReadList<RowKey, SidebarRow>,
        expanded: Signal<HashMap<RowKey, bool>>,
        event: &KeyEvent,
    ) -> bool {
        if !event.modifiers.is_empty() {
            return false;
        }
        let movement = match event.key {
            Key::Up => -1,
            Key::Down => 1,
            Key::Char(digit @ '1'..='9') => (digit as u8 - b'0') as isize,
            Key::Left | Key::Right => {
                let target = w.get(self.focus);
                if let Some(key) =
                    target.filter(|key| matches!(key, RowKey::Folder(_) | RowKey::Archived))
                {
                    w.update(expanded, |expanded| {
                        expanded.insert(key, event.key == Key::Right)
                    });
                    return true;
                }
                return false;
            }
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
        expanded: Signal<HashMap<RowKey, bool>>,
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
            .on_key(move |w, event| self.handle(w, app, rows, expanded, event))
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

pub(super) fn threads(
    b: &mut BuildCx<'_>,
    app: App,
    state: SidebarState,
    projects: ReadSignal<ProjectNames>,
) -> El {
    let rows = sidebar_rows(b, app, state);
    let now = clock(b);
    let navigation = Navigation {
        app,
        rows,
        expanded: state.expanded,
        keyboard: Keyboard::new(b),
    };

    thread_viewport(rows, state.extent, move |b, key, projected| {
        let connectors = connector_segments(b, projected);
        let content = match key {
            RowKey::Thread(id) => row::thread_row(b, id, now, projects, projected, navigation),
            RowKey::Folder(_) | RowKey::Archived => folder_row(b, key, projected, navigation),
            RowKey::Empty => quiet_text(move |r: &mut ReadCx<'_>| {
                if r.with(state.query, |query| query.trim().is_empty())
                    && r.with(state.filter, |filter| *filter == super::ProjectFilter::All)
                {
                    "No threads yet"
                } else {
                    "No threads found"
                }
            })
            .test_id("sidebar-empty")
            .px(8.0)
            .py(7.0),
        };
        row().min_w(0.0).child((
            connectors,
            col().min_w(0.0).grow(1.0).basis(0.0).child(content),
        ))
    })
}

fn sidebar_rows(
    b: &mut BuildCx<'_>,
    app: App,
    state: SidebarState,
) -> ReadList<RowKey, SidebarRow> {
    let observed = app.data.threads.read_only().map(b, |thread| Observed {
        attention: Attention::derive(None, Some(thread)),
        binding: thread.meta.as_ref().map(|meta| meta.driver_binding.clone()),
    });
    let locations = b.memo(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| Locations {
            hosts: catalog_hosts(
                catalog
                    .devices
                    .values()
                    .filter(|device| catalog.paired_devices.contains(&device.id))
                    .map(|device| (device.id.0, device.name.clone()))
                    .collect(),
                catalog
                    .workspaces
                    .values()
                    .flat_map(|workspace| workspace.host_bindings.keys().map(|host| host.0))
                    .chain(
                        catalog
                            .harness_instances
                            .values()
                            .map(|harness| harness.identity.host.0),
                    ),
                local.0,
            ),
            workspaces: catalog
                .workspaces
                .iter()
                .map(|(id, workspace)| {
                    (
                        id.clone(),
                        WorkspaceLocation {
                            label: workspace.name.clone(),
                            host: workspace.select_checkout(local).map(|(host, _)| host.0),
                        },
                    )
                })
                .collect(),
            harnesses: catalog
                .harness_instances
                .values()
                .map(|harness| (harness.identity.clone(), harness.name.clone()))
                .collect(),
            local: local.0,
        })
    });
    // List map suppresses updates when live tokens change without changing
    // attention or Harness assignment.
    let threads = app
        .data
        .summaries
        .read_only()
        .filter_with(b, app.activity.removing, |thread, removing| {
            !removing.contains_key(&thread.id)
        })
        .map(b, SidebarSummary::from);
    // Selection affects tree structure only when it exempts a collapsed row.
    // Visible rows track selection independently of the sorted projection.
    let exempt_selection = b.memo(move |r| {
        if r.get(app.layout.section) != Section::Thread
            || r.with(state.query, |query| !query.trim().is_empty())
        {
            return None;
        }
        let selected = r.get(app.layout.current)?;
        let (collapsed_folder, archived_expanded) = r.with(state.expanded, |expanded| {
            (
                expanded
                    .iter()
                    .any(|(key, open)| matches!(key, RowKey::Folder(_)) && !open),
                expanded.get(&RowKey::Archived).copied().unwrap_or(false),
            )
        });
        (collapsed_folder
            || (!archived_expanded
                && r.with_row(app.data.summaries, &selected, |row| {
                    row.is_some_and(|summary| summary.archived)
                })))
        .then_some(selected)
    });
    b.derive_list(move |r| {
        let selected = r.get(exempt_selection);
        let query = r.get(state.query);
        let filter = r.get(state.filter);
        let expanded = r.get(state.expanded);
        let summaries = r
            .keys(threads)
            .into_iter()
            .filter_map(|id| {
                let summary = r.get_row(threads, &id)?;
                let observed = r.get_row(observed, &id);
                Some((summary, observed))
            })
            .collect::<Vec<_>>();
        r.with(locations, |locations| {
            project_sidebar(
                summaries
                    .iter()
                    .map(|(summary, observed)| (summary, observed.as_ref())),
                &Projection {
                    query: &query,
                    filter: &filter,
                    selected: selected.as_deref(),
                    expanded: &expanded,
                    locations,
                },
            )
            .into_iter()
            .map(|row| (row.key.clone(), row))
            .collect()
        })
    })
}

fn thread_viewport(
    rows: ReadList<RowKey, SidebarRow>,
    extent: ExtentCache<RowKey>,
    mut render: impl FnMut(&mut BuildCx<'_>, &RowKey, RowSignal<SidebarRow>) -> El + 'static,
) -> El {
    let options = VirtualOptions::default()
        .measure_height(|key, _, _| match key {
            RowKey::Thread(_) => THREAD_ROW_HEIGHT + ROW_GAP,
            _ => NAV_ROW_HEIGHT + ROW_GAP,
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
        .child(virtual_each(rows, options, move |b, key, data| {
            col().pb(ROW_GAP).child(render(b, key, data))
        }))
}

#[ui]
fn folder_row(
    b: &mut BuildCx<'_>,
    key: &RowKey,
    projected: RowSignal<SidebarRow>,
    navigation: Navigation,
) -> El {
    let toggle = key.clone();
    let is_open = move |r: &mut ReadCx<'_>| {
        r.try_with(projected, |row| {
            row.folder.as_ref().is_some_and(|folder| folder.expanded)
        })
        .unwrap_or(false)
    };
    let hidden = b.memo(move |r| {
        r.try_with(projected, |row| {
            row.folder.as_ref().map(|folder| folder.hidden)
        })
        .flatten()
        .unwrap_or_default()
    });
    let folder_icon = match key {
        RowKey::Folder(path) => match path.last() {
            Some(Folder::Host(_)) => icons::SERVER,
            Some(Folder::Workspace(_)) => icons::FOLDER,
            Some(Folder::Harness(..) | Folder::Native) => icons::TERMINAL,
            None => icons::FOLDER,
        },
        _ => icons::ARCHIVE,
    };
    let header = nav_row(
        row()
            .gap(5.0)
            .min_w(0.0)
            .align(AlignItems::Center)
            .child(keyed(is_open, |_, open| {
                let glyph = if *open {
                    ActionGlyph::Collapse.icon()
                } else {
                    ActionGlyph::Expand.icon()
                };
                icon(glyph.into()).size(12.0).shrink(0.0).a11y_hidden()
            }))
            .child(
                icon(folder_icon.into())
                    .size(13.0)
                    .shrink(0.0)
                    .a11y_hidden(),
            )
            .child(
                text(move |r: &mut ReadCx<'_>| {
                    r.try_with(projected, |row| {
                        row.folder.as_ref().map(|folder| folder.label.clone())
                    })
                    .flatten()
                    .unwrap_or_default()
                })
                .grow(1.0)
                .min_w(0.0)
                .text_overflow(TextOverflow::Ellipsis),
            )
            .child(show(
                move |r| r.get(hidden) > 0,
                move |_| {
                    telemetry(move |r: &mut ReadCx<'_>| r.get(hidden).to_string())
                        .text_size(11.0)
                        .shrink(0.0)
                },
            )),
    )
    .compiled_style(&GROUP_STYLE)
    .grow(1.0)
    .test_id(key.test_id())
    .expanded(is_open)
    .a11y_value(move |r: &mut ReadCx<'_>| {
        let count = r.get(hidden);
        if count == 0 {
            String::new()
        } else {
            format!("{count} settled threads")
        }
    })
    .on_press(move |w| {
        navigation.cancel_preview(w);
        let open = w.read(is_open);
        w.update(navigation.expanded, |expanded| {
            expanded.insert(toggle.clone(), !open)
        });
    });
    let header = navigation.row(b, key, header);
    match key {
        RowKey::Folder(parts) => match parts.last() {
            Some(Folder::Workspace(id)) => row()
                .min_w(0.0)
                .grow(1.0)
                .align(AlignItems::Center)
                .child((header, workspace_actions(b, navigation.app, id))),
            _ => header,
        },
        _ => header,
    }
}

fn workspace_actions(b: &mut BuildCx<'_>, app: App, id: &str) -> El {
    let workspace = id.to_owned();
    let open = b.signal(false);
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id(format!("sidebar-workspace-actions-{id}"))
        .popup(PopupOptions::default().placement(Placement::BELOW.align(Align::End).fit(true)))
        .trigger(
            icon_button(ActionGlyph::More.icon())
                .label("Workspace actions")
                .build(),
        )
        .content(move |_| {
            let new = workspace.clone();
            let folder = workspace.clone();
            let can_open = workspace.clone();
            col().p(4.0).min_w(154.0).child((
                nav_row(text("New thread")).on_press(move |w| {
                    w.set(open, false);
                    app.begin_new_in(w, new.clone());
                }),
                show(
                    move |r| {
                        let local = app.local_device(r);
                        r.with(app.data.catalog, |catalog| {
                            catalog
                                .workspaces
                                .get(&can_open)
                                .is_some_and(|workspace| workspace.checkout(local).is_some())
                        })
                    },
                    move |_| {
                        let folder = folder.clone();
                        nav_row(text("Open folder")).on_press(move |w| {
                            let checkout = w.read(|r| {
                                let local = app.local_device(r);
                                r.with(app.data.catalog, |catalog| {
                                    catalog
                                        .workspaces
                                        .get(&folder)
                                        .and_then(|workspace| workspace.checkout(local))
                                        .map(|checkout| checkout.root_path.clone())
                                })
                            });
                            if let Some(path) = checkout {
                                let platform = w.read(|r| app.platform(r));
                                if let Err(error) = platform
                                    .open_workspace(Path::new(&path), WorkspaceDestination::Folder)
                                {
                                    app.report(w, error);
                                }
                            }
                            w.set(open, false);
                        })
                    },
                ),
                nav_row(text("Workspace settings")).on_press(move |w| {
                    w.set(open, false);
                    w.request_command("octoii.settings.workspaces");
                }),
            ))
        })
        .build(b)
        .shrink(0.0)
}

fn connector_segments(b: &mut BuildCx<'_>, projected: RowSignal<SidebarRow>) -> El {
    let segments = b.derive_list(move |r| {
        r.try_with(projected, |row| {
            row.connectors.iter().copied().enumerate().collect()
        })
        .unwrap_or_default()
    });
    row()
        .a11y_hidden()
        .shrink(0.0)
        .child(each(segments, |_, _, kind| {
            let vertical = move |r: &mut ReadCx<'_>| r.try_get(kind);
            el().position(Position::Relative)
                .w(BRANCH_WIDTH)
                .h(rel(1.0))
                .shrink(0.0)
                .child(show(
                    move |r| {
                        matches!(
                            vertical(r),
                            Some(Connector::Rail | Connector::Branch | Connector::Elbow)
                        )
                    },
                    move |_| {
                        el().position(Position::Absolute)
                            .left(BRANCH_WIDTH / 2.0)
                            .top(0.0)
                            .w(1.0)
                            .style_with(move |r, style| {
                                style.h(if vertical(r) == Some(Connector::Elbow) {
                                    rel(0.5)
                                } else {
                                    rel(1.0)
                                })
                            })
                            .bg(HAIRLINE)
                    },
                ))
                .child(show(
                    move |r| matches!(vertical(r), Some(Connector::Branch | Connector::Elbow)),
                    |_| {
                        el().position(Position::Absolute)
                            .left(BRANCH_WIDTH / 2.0)
                            .top(rel(0.5))
                            .w(BRANCH_WIDTH / 2.0)
                            .h(1.0)
                            .bg(HAIRLINE)
                    },
                ))
        }))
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
                    let key = RowKey::Thread(index.to_string());
                    (
                        key.clone(),
                        SidebarRow {
                            key,
                            attention: Attention::Settled,
                            folder: None,
                            connectors: Vec::new(),
                        },
                    )
                }));
                let extent = ExtentCache::new(b);
                col().w(220.0).h(180.0).child(thread_viewport(
                    rows.read_only(),
                    extent,
                    |_, key, _| {
                        nav_row(text(key.test_id()))
                            .test_id(key.test_id())
                            .h(THREAD_ROW_HEIGHT)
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
        assert!((offset - (extent - bounds.h)).abs() < 0.5);
        let last = tree.test_ids("sidebar-thread-63")[0];
        assert!(tree.is_focusable(last));
    }
}
