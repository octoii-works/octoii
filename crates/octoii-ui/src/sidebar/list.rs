mod row;

use std::{
    cmp::Reverse,
    collections::BTreeSet,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use octara::prelude::*;
use octara_icons as icons;
use octoii_core::catalog::{ThreadStatus, ThreadSummary};

use crate::{
    App,
    design::{
        controls::{nav_row, quiet_text},
        tokens::{NAV_ROW_HEIGHT, THREAD_ROW_HEIGHT},
    },
};

use self::row::thread_row;
use super::{ProjectFilter, ProjectNames};
use crate::bridge::thread_title_text;

const TOP_PADDING: f32 = 6.0;
const ROW_GAP: f32 = 2.0;

pub(super) fn threads(
    b: &mut BuildCx<'_>,
    app: App,
    query: Signal<String>,
    filter: Signal<ProjectFilter>,
    projects: ReadSignal<ProjectNames>,
) -> El {
    let search = thread_search(b, query, filter, projects);
    let settled_open = b.signal(false);
    b.watch(
        move |r| r.with(query, |query| !query.trim().is_empty()),
        move |w, searching, _| {
            if *searching {
                w.set_if_changed(settled_open, true);
            }
        },
    );
    let summaries =
        app.data
            .summaries
            .read_only()
            .filter_with(b, app.activity.removing, |thread, removing| {
                !removing.contains_key(&thread.id)
            });
    let matches = summaries.filter_with(b, search, ThreadSearch::includes);
    let threads = sorted_shelves(b, matches);
    let active = threads.filter(b, |shelf| matches!(shelf, Shelf::Active));
    let settled = threads.filter(b, |shelf| matches!(shelf, Shelf::Settled));
    let rows = sidebar_rows(b, active, settled, settled_open, app.layout.current);
    let now = clock(b);

    thread_viewport(b, rows, move |b, row| match row {
        SidebarRow::Thread(id) => thread_row(b, app, id, now, projects),
        SidebarRow::SettledHeader => settled_header(settled, settled_open),
        SidebarRow::Empty => quiet_text(move |r: &mut ReadCx<'_>| {
            if r.len(app.data.summaries) == 0 {
                "No threads yet"
            } else {
                "No threads found"
            }
        })
        .test_id("sidebar-empty")
        .px(8.0)
        .py(7.0),
    })
}

fn thread_viewport(
    b: &mut BuildCx<'_>,
    rows: ReadList<SidebarRow, ()>,
    mut render: impl FnMut(&mut BuildCx<'_>, &SidebarRow) -> El + 'static,
) -> El {
    let options = VirtualOptions::default()
        .measure_height(|row, _, _| match row {
            SidebarRow::Thread(_) => THREAD_ROW_HEIGHT + ROW_GAP,
            SidebarRow::SettledHeader => NAV_ROW_HEIGHT + ROW_GAP,
            SidebarRow::Empty => NAV_ROW_HEIGHT,
        })
        .extent_cache(ExtentCache::new(b))
        .row_label(|row| match row {
            SidebarRow::Thread(id) => format!("thread-{id}"),
            SidebarRow::SettledHeader => "archived".into(),
            SidebarRow::Empty => "empty".into(),
        });
    col()
        .test_id("sidebar-threads")
        .min_h(0.0)
        .basis(0.0)
        .grow(1.0)
        .mt(TOP_PADDING)
        .contain_strict()
        .scroll_policy(ScrollPolicy {
            axes: ScrollAxes::Y,
            ..Default::default()
        })
        .child(virtual_each(rows, options, move |b, row, _| {
            col().pb(ROW_GAP).child(render(b, row))
        }))
}

#[derive(PartialEq, Eq)]
enum Shelf {
    Active,
    Settled,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SidebarRow {
    Thread(String),
    SettledHeader,
    Empty,
}

fn sidebar_rows(
    b: &mut BuildCx<'_>,
    active: ReadList<String, Shelf>,
    settled: ReadList<String, Shelf>,
    open: Signal<bool>,
    current: Signal<Option<String>>,
) -> ReadList<SidebarRow, ()> {
    let has_settled = b.memo(move |r| r.len(settled) > 0);
    let selected_settled =
        b.memo(move |r| r.get(current).filter(|id| r.rank(settled, id).is_some()));
    b.derive_list(move |r| {
        let mut rows: Vec<_> = r
            .keys(active)
            .into_iter()
            .map(|id| (SidebarRow::Thread(id), ()))
            .collect();
        if r.get(has_settled) {
            rows.push((SidebarRow::SettledHeader, ()));
            if r.get(open) {
                rows.extend(
                    r.keys(settled)
                        .into_iter()
                        .map(|id| (SidebarRow::Thread(id), ())),
                );
            } else if let Some(id) = r.get(selected_settled) {
                rows.push((SidebarRow::Thread(id), ()));
            }
        } else if rows.is_empty() {
            rows.push((SidebarRow::Empty, ()));
        }
        rows
    })
}

#[derive(PartialEq)]
struct ThreadSearch {
    query: String,
    project: ProjectFilter,
    matching_workspaces: BTreeSet<String>,
}

impl ThreadSearch {
    fn includes(thread: &ThreadSummary, search: &Self) -> bool {
        search.project.includes(thread.workspace_id.as_deref())
            && (search.query.is_empty()
                || thread
                    .workspace_id
                    .as_ref()
                    .is_some_and(|id| search.matching_workspaces.contains(id))
                || thread_title_text(Some(thread))
                    .to_lowercase()
                    .contains(&search.query))
    }
}

fn thread_search(
    b: &mut BuildCx<'_>,
    query: Signal<String>,
    filter: Signal<ProjectFilter>,
    projects: ReadSignal<ProjectNames>,
) -> ReadSignal<ThreadSearch> {
    let query = b.memo(move |r| r.with(query, |query| query.trim().to_lowercase()));
    b.memo(move |r| {
        let query = r.get(query);
        let project = r.get(filter);
        let matching_workspaces = if query.is_empty() || project == ProjectFilter::Unassigned {
            BTreeSet::new()
        } else {
            r.with(projects, |projects| {
                projects
                    .iter()
                    .filter(|(id, name)| {
                        project.includes(Some(id)) && name.label.to_lowercase().contains(&query)
                    })
                    .map(|(id, _)| id.clone())
                    .collect()
            })
        };
        ThreadSearch {
            query,
            project,
            matching_workspaces,
        }
    })
}

fn sorted_shelves(
    b: &mut BuildCx<'_>,
    threads: ReadList<String, ThreadSummary>,
) -> ReadList<String, Shelf> {
    threads
        .sort_by(b, |thread| {
            let standing = match thread.status {
                ThreadStatus::WaitingApproval => 0,
                ThreadStatus::Running => 1,
                ThreadStatus::Idle => 2,
                ThreadStatus::Dormant => 3,
            };
            (
                thread.archived,
                !thread.archived && !thread.pinned,
                if thread.archived { 0 } else { standing },
                Reverse(thread.updated_hlc),
                // Octara breaks equal sort keys by when a row joined the view.
                thread.id.clone(),
            )
        })
        .map(b, |thread| {
            if thread.archived {
                Shelf::Settled
            } else {
                Shelf::Active
            }
        })
}

fn settled_header(threads: ReadList<String, Shelf>, open: Signal<bool>) -> El {
    nav_row(
        row()
            .gap(5.0)
            .child(keyed(
                move |r| r.get(open),
                |_, open| {
                    let glyph = if *open {
                        icons::CHEVRON_DOWN
                    } else {
                        icons::CHEVRON_RIGHT
                    };
                    icon(glyph.into()).size(13.0).shrink(0.0).a11y_hidden()
                },
            ))
            .child(text("Archived").grow(1.0))
            .child(quiet_text(move |r: &mut ReadCx<'_>| {
                r.len(threads).to_string()
            })),
    )
    .test_id("sidebar-settled-toggle")
    .expanded(open)
    .text_color(ColorToken::TextMuted)
    .text_size(12.0)
    .on_press(move |w| w.update(open, |open| *open = !*open))
}

fn clock(b: &mut BuildCx<'_>) -> Signal<u64> {
    let base = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default();
    let now = b.signal(base);
    b.spawn("sidebar-clock", move |task| async move {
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
    use std::{cell::Cell, rc::Rc, sync::Arc, time::Instant};

    use octara::{
        Input, InteractionEvent, PaintItem, PointerId, PointerKind, WheelPhase, WindowRuntime,
        model::input::{Button, Modifiers},
        runtime::ReactiveWorld,
    };
    use octara_inspect::HeadlessDriver;
    use octoii_client::reactive::Projection;
    use serde_json::json;

    use super::*;
    use crate::{
        bridge::Bridge,
        sidebar::{project_names, thread_title},
    };

    fn summary(id: &str) -> ThreadSummary {
        serde_json::from_value(json!({
            "id": id,
            "scope_id": "00000000000000000000000000000000",
            "title": "Thread",
            "pinned": false,
            "archived": false,
            "status": "idle",
            "updated_hlc": { "physical_ms": 1, "logical": 0, "node_id": 0 },
        }))
        .unwrap()
    }

    fn workspace(name: &str) -> octoii_core::catalog::WorkspaceSpec {
        serde_json::from_value(json!({
            "id": "project",
            "name": name,
            "host_bindings": {
                ("0".repeat(64)): { "root_path": "/work", "state": "ready" }
            },
        }))
        .unwrap()
    }

    #[test]
    fn wheel_and_scrollbar_reach_the_last_archived_row() {
        const ARCHIVED: usize = 64;
        let mut driver = HeadlessDriver::default();
        let id = driver
            .app_mut()
            .open_window(WindowOptions::default(), |b| {
                let active = b.list_from([("active".to_owned(), Shelf::Active)]);
                let settled =
                    b.list_from((0..ARCHIVED).map(|i| (format!("archived-{i}"), Shelf::Settled)));
                let open = b.signal(true);
                let current = b.signal(None);
                let rows = sidebar_rows(b, active.read_only(), settled.read_only(), open, current);
                col()
                    .w(220.0)
                    .h(180.0)
                    .child(thread_viewport(b, rows, move |_, row| match row {
                        SidebarRow::Thread(id) => nav_row(text(id.clone()))
                            .test_id(id.clone())
                            .label(id.clone())
                            .h(THREAD_ROW_HEIGHT)
                            .on_press(|_| {}),
                        SidebarRow::SettledHeader => settled_header(settled.read_only(), open),
                        SidebarRow::Empty => unreachable!(),
                    }))
            })
            .unwrap();
        let last = format!("archived-{}", ARCHIVED - 1);
        let window = driver.app().runtime().window(id).unwrap();
        let port = window.tree().test_ids("sidebar-threads")[0];
        let bounds = window.geometry(port).unwrap().rect;
        assert!(window.tree().test_ids(&last).is_empty());
        assert!(window.tree().children(port).len() < ARCHIVED / 2);

        let dispatch = |driver: &mut HeadlessDriver, event| {
            driver.dispatch(id, Input::Interaction(event)).unwrap();
        };
        let mods = Modifiers::empty();
        let wheel = |driver: &mut HeadlessDriver, y| {
            dispatch(
                driver,
                InteractionEvent::Wheel {
                    pos: point(bounds.x + bounds.w / 2.0, bounds.y + 5.0),
                    delta: Vec2::new(0.0, y),
                    phase: WheelPhase::Discrete,
                    mods,
                },
            );
        };
        wheel(&mut driver, 10_000.0);
        driver.advance_to(Duration::from_secs(1)).unwrap();
        assert_last_visible(driver.app().runtime().window(id).unwrap(), &last);

        wheel(&mut driver, -10_000.0);
        driver.advance_to(Duration::from_secs(2)).unwrap();
        let pointer = PointerId(1);
        dispatch(
            &mut driver,
            InteractionEvent::PointerMove {
                id: pointer,
                pos: point(bounds.x + bounds.w - 5.0, bounds.y + 5.0),
                mods,
            },
        );
        let window = driver.app().runtime().window(id).unwrap();
        assert_eq!(window.tree().scroll(port).unwrap().offset.y, 0.0);
        let thumb = window
            .last_commit()
            .unwrap()
            .draw
            .as_ref()
            .unwrap()
            .placed_items()
            .find_map(|placed| match placed.resolve().as_ref() {
                PaintItem::Quad(quad) if quad.source == port => Some(quad.rect),
                _ => None,
            })
            .unwrap();
        let grab = point(thumb.x + thumb.w / 2.0, thumb.y + thumb.h / 2.0);
        let target = window.hit_test(grab).unwrap();
        dispatch(
            &mut driver,
            InteractionEvent::PointerDown {
                id: pointer,
                kind: PointerKind::Mouse,
                target,
                pos: grab,
                button: Button::Primary,
                mods,
            },
        );
        let end = point(grab.x, bounds.y + bounds.h);
        dispatch(
            &mut driver,
            InteractionEvent::PointerMove {
                id: pointer,
                pos: end,
                mods,
            },
        );
        dispatch(
            &mut driver,
            InteractionEvent::PointerUp {
                id: pointer,
                pos: end,
                target: None,
                mods,
            },
        );
        assert_last_visible(driver.app().runtime().window(id).unwrap(), &last);
    }

    fn assert_last_visible(window: &WindowRuntime, name: &str) {
        let tree = window.tree();
        let port = tree.test_ids("sidebar-threads")[0];
        let bounds = window.geometry(port).unwrap().rect;
        let extent = tree.virtual_extent(port).unwrap().content_size.height;
        let offset = tree.scroll(port).unwrap().offset.y;
        assert!((offset - (extent - bounds.h)).abs() < 0.5);
        let last = tree.test_ids(name)[0];
        assert!(tree.is_focusable(last));
        assert_eq!(tree.semantics(last).unwrap().label.as_deref(), Some(name));
        let rect = window.geometry(last).unwrap().rect;
        let slot = tree
            .slot_origin(tree.physical_parent(last).unwrap())
            .unwrap()
            .0;
        let center = point(
            bounds.x + slot.x + rect.x + rect.w / 2.0,
            bounds.y + slot.y + rect.y + rect.h / 2.0 - offset,
        );
        assert_eq!(
            window.hit_test(center).unwrap().action.unwrap().node(),
            Some(last)
        );
    }

    #[test]
    fn summary_updates_are_keyed_under_catalog_and_live_traffic() {
        const ROWS: usize = 512;
        let id = "thread-256".to_owned();
        let mut previous = Projection::default();
        previous.threads.insert(id.clone(), Arc::default());
        let catalog = Arc::make_mut(&mut previous.catalog);
        catalog
            .workspaces
            .insert("project".into(), workspace("Project"));
        for index in 0..ROWS {
            let id = format!("thread-{index:03}");
            let mut thread = summary(&id);
            thread.workspace_id = Some("project".into());
            catalog.threads.insert(id, thread);
        }

        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let predicates = Rc::new(Cell::new(0));
        let subscribers = Rc::new(Cell::new(0));
        let (bridge, matches, shelves, rows, titles) = {
            let b = &mut world.build(scope, None);
            let bridge = Bridge::new(b, &previous);
            let query = b.signal("  PrOjEcT  ".to_owned());
            let project = b.signal(ProjectFilter::All);
            let projects = project_names(b, bridge.catalog);
            let search = thread_search(b, query, project, projects);
            let matches = bridge.summaries.read_only().filter_with(b, search, {
                let predicates = predicates.clone();
                move |row, search| {
                    predicates.set(predicates.get() + 1);
                    ThreadSearch::includes(row, search)
                }
            });
            let shelves = sorted_shelves(b, matches);
            let active = shelves.filter(b, |shelf| matches!(shelf, Shelf::Active));
            let settled = shelves.filter(b, |shelf| matches!(shelf, Shelf::Settled));
            let open = b.signal(false);
            let current = b.signal(None);
            let rows = sidebar_rows(b, active, settled, open, current);
            let titles = previous
                .catalog
                .threads
                .keys()
                .cloned()
                .map(|id| {
                    let subscribers = subscribers.clone();
                    b.memo(move |r| {
                        subscribers.set(subscribers.get() + 1);
                        r.with_row(bridge.summaries, &id, thread_title)
                    })
                })
                .collect::<Vec<_>>();
            (bridge, matches, shelves, rows, titles)
        };
        let r = &mut world.read();
        assert_eq!(r.len(shelves), ROWS);
        assert_eq!(r.len(rows), ROWS);
        assert!(titles.iter().all(|title| r.get(*title) == "Thread"));
        let mut summaries_cursor = r.list_cursor(bridge.summaries);
        let mut matches_cursor = r.list_cursor(matches);
        let mut shelves_cursor = r.list_cursor(shelves);
        let mut rows_cursor = r.list_cursor(rows);
        assert_eq!(
            (predicates.replace(0), subscribers.replace(0)),
            (ROWS, ROWS)
        );

        let mut changed = previous.clone();
        Arc::make_mut(&mut changed.catalog)
            .threads
            .get_mut(&id)
            .unwrap()
            .title = "Renamed".into();
        let start = Instant::now();
        bridge.apply(&mut world.write(scope, None), &previous, &changed);
        world.flush_derivations();
        let elapsed = start.elapsed();
        assert_eq!(world.read().get(titles[256]), "Renamed");
        assert_eq!((predicates.replace(0), subscribers.replace(0)), (1, 1));
        let r = &mut world.read();
        assert_eq!(
            r.list_changes(bridge.summaries, &mut summaries_cursor),
            Changes::Delta(vec![ListDelta::Update(id.clone())])
        );
        assert_eq!(
            r.list_changes(matches, &mut matches_cursor),
            Changes::Delta(vec![ListDelta::Update(id.clone())])
        );
        assert_eq!(
            r.list_changes(shelves, &mut shelves_cursor),
            Changes::Delta(vec![])
        );
        assert_eq!(
            r.list_changes(rows, &mut rows_cursor),
            Changes::Delta(vec![])
        );
        eprintln!(
            "{ROWS} summaries, one title change: 1 predicate, 1 subscriber, 1 summary delta, 1 filter delta, 0 shelf deltas in {elapsed:?}"
        );

        let mut moved = changed.clone();
        Arc::make_mut(&mut moved.catalog)
            .threads
            .get_mut(&id)
            .unwrap()
            .updated_hlc
            .physical_ms += 1;
        let start = Instant::now();
        bridge.apply(&mut world.write(scope, None), &changed, &moved);
        world.flush_derivations();
        let elapsed = start.elapsed();
        assert_eq!((predicates.replace(0), subscribers.replace(0)), (1, 1));
        let r = &mut world.read();
        assert_eq!(r.row(shelves, 0), Some(id.clone()));
        assert_eq!(
            r.list_changes(bridge.summaries, &mut summaries_cursor),
            Changes::Delta(vec![ListDelta::Update(id.clone())])
        );
        assert_eq!(
            r.list_changes(matches, &mut matches_cursor),
            Changes::Delta(vec![ListDelta::Update(id.clone())])
        );
        assert_eq!(
            r.list_changes(shelves, &mut shelves_cursor),
            Changes::Delta(vec![ListDelta::Move {
                key: id.clone(),
                to: 0
            }])
        );
        assert_eq!(
            r.list_changes(rows, &mut rows_cursor),
            Changes::Delta(vec![ListDelta::Move {
                key: SidebarRow::Thread(id.clone()),
                to: 0,
            }])
        );
        eprintln!(
            "{ROWS} summaries, one timestamp change: 1 predicate, 1 subscriber, 1 summary delta, 1 filter delta, 1 shelf move in {elapsed:?}"
        );

        let mut catalog_only = moved.clone();
        let catalog = Arc::make_mut(&mut catalog_only.catalog);
        catalog.secret_names.insert("secret".into());
        let project = catalog.workspaces.get_mut("project").unwrap();
        project.host_bindings.values_mut().next().unwrap().root_path = "/moved".into();
        let mut focus_only = catalog_only.clone();
        focus_only.focused_views.insert(id, "terminal".into());

        let start = Instant::now();
        bridge.apply(&mut world.write(scope, None), &moved, &catalog_only);
        world.flush_derivations();
        bridge.apply(&mut world.write(scope, None), &catalog_only, &focus_only);
        world.flush_derivations();
        let elapsed = start.elapsed();
        assert_eq!((predicates.get(), subscribers.get()), (0, 0));
        let r = &mut world.read();
        assert_eq!(
            r.list_changes(bridge.summaries, &mut summaries_cursor),
            Changes::Delta(vec![])
        );
        assert_eq!(
            r.list_changes(matches, &mut matches_cursor),
            Changes::Delta(vec![])
        );
        assert_eq!(
            r.list_changes(shelves, &mut shelves_cursor),
            Changes::Delta(vec![])
        );
        assert_eq!(
            r.list_changes(rows, &mut rows_cursor),
            Changes::Delta(vec![])
        );
        eprintln!(
            "{ROWS} summaries, unrelated catalog and live updates: 0 predicates, subscribers, or sidebar list deltas in {elapsed:?}"
        );
    }

    #[test]
    fn sidebar_preserves_tie_order_and_settled_membership_across_changes() {
        let mut initial = Projection::default();
        let catalog = Arc::make_mut(&mut initial.catalog);
        let mut child = summary("c");
        child.parent_thread_id = Some("b".into());
        child.workspace_id = Some("project".into());
        catalog.threads.insert("b".into(), summary("b"));
        catalog.threads.insert("c".into(), child);
        catalog
            .workspaces
            .insert("project".into(), workspace("Project"));

        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let (bridge, query, project, rows, settled_open, current) = {
            let b = &mut world.build(scope, None);
            let bridge = Bridge::new(b, &initial);
            let query = b.signal(String::new());
            let project = b.signal(ProjectFilter::All);
            let projects = project_names(b, bridge.catalog);
            let search = thread_search(b, query, project, projects);
            let matches =
                bridge
                    .summaries
                    .read_only()
                    .filter_with(b, search, ThreadSearch::includes);
            let threads = sorted_shelves(b, matches);
            let active = threads.filter(b, |shelf| matches!(shelf, Shelf::Active));
            let settled = threads.filter(b, |shelf| matches!(shelf, Shelf::Settled));
            let settled_open = b.signal(false);
            let current = b.signal(None);
            (
                bridge,
                query,
                project,
                sidebar_rows(b, active, settled, settled_open, current),
                settled_open,
                current,
            )
        };
        let thread = |id: &str| SidebarRow::Thread(id.into());
        assert_eq!(world.read().keys(rows), [thread("b"), thread("c")]);
        assert_eq!(
            world.read().get_row(bridge.child_counts, &"b".into()),
            Some(1)
        );

        let mut inserted = initial.clone();
        let catalog = Arc::make_mut(&mut inserted.catalog);
        catalog.threads.insert("a".into(), summary("a"));
        catalog.threads.get_mut("c").unwrap().parent_thread_id = Some("a".into());
        bridge.apply(&mut world.write(scope, None), &initial, &inserted);
        assert_eq!(
            world.read().keys(rows),
            [thread("a"), thread("b"), thread("c")]
        );
        assert_eq!(world.read().get_row(bridge.child_counts, &"b".into()), None);
        assert_eq!(
            world.read().get_row(bridge.child_counts, &"a".into()),
            Some(1)
        );

        let mut archived = inserted.clone();
        let catalog = Arc::make_mut(&mut archived.catalog);
        catalog.threads.get_mut("c").unwrap().archived = true;
        catalog.threads.get_mut("b").unwrap().status = ThreadStatus::Running;
        world.write(scope, None).set(current, Some("c".into()));
        bridge.apply(&mut world.write(scope, None), &inserted, &archived);
        let header = SidebarRow::SettledHeader;
        let a = thread("a");
        let b = thread("b");
        let c = thread("c");
        assert_eq!(
            world.read().keys(rows),
            [b.clone(), a.clone(), header.clone(), c.clone()]
        );
        let mut w = world.write(scope, None);
        w.set(settled_open, true);
        w.set(current, None);
        assert_eq!(w.keys(rows), [b.clone(), a.clone(), header.clone(), c]);
        w.set(settled_open, false);
        assert_eq!(w.keys(rows), [b.clone(), a.clone(), header.clone()]);
        assert_eq!(world.read().get_row(bridge.child_counts, &"a".into()), None);

        world.write(scope, None).set(query, " PROJECT ".into());
        assert_eq!(
            world.read().keys(rows).as_slice(),
            std::slice::from_ref(&header)
        );
        let mut renamed = archived.clone();
        Arc::make_mut(&mut renamed.catalog)
            .workspaces
            .get_mut("project")
            .unwrap()
            .name = "Renamed".into();
        bridge.apply(&mut world.write(scope, None), &archived, &renamed);
        assert_eq!(world.read().keys(rows), [SidebarRow::Empty]);

        let mut w = world.write(scope, None);
        w.set(query, String::new());
        w.set(project, ProjectFilter::Unassigned);
        assert_eq!(w.keys(rows), [b, a]);
        w.set(project, ProjectFilter::Workspace("project".into()));
        assert_eq!(w.keys(rows), [header]);

        let mut removed = renamed.clone();
        let threads = &mut Arc::make_mut(&mut removed.catalog).threads;
        threads.remove("a");
        threads.remove("c");
        bridge.apply(&mut w, &renamed, &removed);
        assert_eq!(w.keys(bridge.summaries), ["b"]);
        assert_eq!(w.keys(rows), [SidebarRow::Empty]);
    }
}
