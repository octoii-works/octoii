mod row;

use std::{
    cmp::Reverse,
    collections::BTreeSet,
    ops::Range,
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
const ROW_PITCH: f32 = THREAD_ROW_HEIGHT + ROW_GAP;
const OVERSCAN: usize = 2;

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
    let settled = threads.filter(b, |shelf| matches!(shelf, Shelf::Settled(_)));
    let visible = visible_settled(b, settled, settled_open, app.layout.current);
    let now = clock(b);
    let geometry = b.signal(None::<LayoutBox>);
    let scroll = b.signal(Vec2::default());
    let settled_header = b.signal(None::<LayoutBox>);
    let viewport = b.viewport();
    let viewport_span = b.memo(move |r| {
        let height = r.get(geometry).map_or_else(
            || r.get(viewport).unobscured_size().height,
            |layout| layout.rect.h,
        );
        (r.get(scroll).y - TOP_PADDING, height)
    });
    let active_window = b.memo(move |r| {
        let (top, height) = r.get(viewport_span);
        visible_ranks(top, height)
    });
    let settled_window = b.memo(move |r| {
        let (top, height) = r.get(viewport_span);
        let active_end = r.len(active) as f32 * ROW_PITCH;
        let header = r
            .get(settled_header)
            .map_or(NAV_ROW_HEIGHT, |layout| layout.rect.h);
        visible_ranks(top - active_end - header, height)
    });

    col()
        .test_id("sidebar-threads")
        .min_h(0.0)
        .grow(1.0)
        .overflow_y(Overflow::Scroll)
        .observe_geometry(geometry)
        .observe_scroll(scroll)
        .pt(TOP_PADDING)
        .gap(ROW_GAP)
        .child(show(
            move |r| r.len(threads) == 0,
            move |_| {
                quiet_text(move |r: &mut ReadCx<'_>| {
                    if r.len(app.data.summaries) == 0 {
                        "No threads yet"
                    } else {
                        "No threads found"
                    }
                })
                .test_id("sidebar-empty")
                .px(8.0)
                .py(7.0)
            },
        ))
        .child(thread_rows(active, active_window, app, now, projects))
        .child(show(
            move |r| r.len(settled) > 0,
            move |_| {
                settled_shelf(
                    settled,
                    settled_open,
                    settled_header,
                    thread_rows(visible, settled_window, app, now, projects),
                )
            },
        ))
}

fn visible_ranks(top: f32, height: f32) -> Range<usize> {
    let bottom = top + height;
    if bottom <= 0.0 {
        return 0..0;
    }
    let first = (top / ROW_PITCH).floor() as usize;
    let end = (bottom / ROW_PITCH).ceil() as usize;
    first.saturating_sub(OVERSCAN)..end.saturating_add(OVERSCAN)
}

fn thread_rows(
    rows: ReadList<String, Shelf>,
    window: ReadSignal<Range<usize>>,
    app: App,
    now: Signal<u64>,
    projects: ReadSignal<ProjectNames>,
) -> View {
    each(rows, move |b, id, _| {
        let key = id.clone();
        // Retain the navigation button for Tab and assistive technology. Only
        // the visible rows need their title, badges, status, and metadata.
        let visible = b.memo(move |r: &mut ReadCx<'_>| {
            r.rank(rows, &key)
                .is_some_and(|rank| r.with(window, |window| window.contains(&rank)))
        });
        thread_row(b, app, id, now, projects, visible)
    })
}

#[derive(PartialEq, Eq)]
enum Shelf {
    Active,
    Settled(String),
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
                Shelf::Settled(thread.id.clone())
            } else {
                Shelf::Active
            }
        })
}

fn settled_shelf(
    threads: ReadList<String, Shelf>,
    open: Signal<bool>,
    header: Signal<Option<LayoutBox>>,
    rows: View,
) -> El {
    col()
        .test_id("sidebar-settled")
        .child(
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
            .observe_geometry(header)
            .controls("sidebar-settled-rows")
            .expanded(open)
            .text_color(ColorToken::TextMuted)
            .text_size(12.0)
            .on_press(move |w| w.update(open, |open| *open = !*open)),
        )
        .child(col().id("sidebar-settled-rows").gap(ROW_GAP).child(rows))
}

#[derive(PartialEq)]
enum SettledRows {
    All,
    Selected(Option<String>),
}

fn visible_settled(
    b: &mut BuildCx<'_>,
    threads: ReadList<String, Shelf>,
    open: Signal<bool>,
    current: Signal<Option<String>>,
) -> ReadList<String, Shelf> {
    let visibility = b.memo(move |r| {
        if r.get(open) {
            SettledRows::All
        } else {
            let selected = r.get(current).filter(|id| r.rank(threads, id).is_some());
            SettledRows::Selected(selected)
        }
    });
    threads.filter_with(b, visibility, |shelf, visibility| {
        match (shelf, visibility) {
            (_, SettledRows::All) => true,
            (Shelf::Settled(id), SettledRows::Selected(selected)) => selected.as_ref() == Some(id),
            _ => false,
        }
    })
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

    use octara::runtime::ReactiveWorld;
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
            "root_path": "/work",
            "host_device_id": "0".repeat(64),
            "sync_scope_id": null,
        }))
        .unwrap()
    }

    #[test]
    fn row_window_tracks_partial_rows_and_skips_a_shelf_below_the_viewport() {
        assert_eq!(visible_ranks(-TOP_PADDING, ROW_PITCH), 0..3);
        assert_eq!(visible_ranks(3.0 * ROW_PITCH, ROW_PITCH), 1..6);
        assert_eq!(visible_ranks(3.0 * ROW_PITCH + 1.0, ROW_PITCH), 1..7);
        assert_eq!(visible_ranks(-2.0 * ROW_PITCH, ROW_PITCH), 0..0);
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
        let (bridge, matches, shelves, titles) = {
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
            (bridge, matches, shelves, titles)
        };
        let r = &mut world.read();
        assert_eq!(r.len(shelves), ROWS);
        assert!(titles.iter().all(|title| r.get(*title) == "Thread"));
        let mut summaries_cursor = r.list_cursor(bridge.summaries);
        let mut matches_cursor = r.list_cursor(matches);
        let mut shelves_cursor = r.list_cursor(shelves);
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
        eprintln!(
            "{ROWS} summaries, one timestamp change: 1 predicate, 1 subscriber, 1 summary delta, 1 filter delta, 1 shelf move in {elapsed:?}"
        );

        let mut catalog_only = moved.clone();
        let catalog = Arc::make_mut(&mut catalog_only.catalog);
        catalog.secret_names.insert("secret".into());
        catalog.workspaces.get_mut("project").unwrap().root_path = "/moved".into();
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
        let (bridge, query, project, active, settled, visible, settled_open, current) = {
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
            let settled = threads.filter(b, |shelf| matches!(shelf, Shelf::Settled(_)));
            let settled_open = b.signal(false);
            let current = b.signal(None);
            (
                bridge,
                query,
                project,
                threads.filter(b, |shelf| matches!(shelf, Shelf::Active)),
                settled,
                visible_settled(b, settled, settled_open, current),
                settled_open,
                current,
            )
        };
        assert_eq!(world.read().keys(active), ["b", "c"]);
        assert_eq!(
            world.read().get_row(bridge.child_counts, &"b".into()),
            Some(1)
        );

        let mut inserted = initial.clone();
        let catalog = Arc::make_mut(&mut inserted.catalog);
        catalog.threads.insert("a".into(), summary("a"));
        catalog.threads.get_mut("c").unwrap().parent_thread_id = Some("a".into());
        bridge.apply(&mut world.write(scope, None), &initial, &inserted);
        assert_eq!(world.read().keys(active), ["a", "b", "c"]);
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
        assert_eq!(world.read().len(visible), 0);
        bridge.apply(&mut world.write(scope, None), &inserted, &archived);
        assert_eq!(world.read().keys(active), ["b", "a"]);
        assert_eq!(world.read().keys(settled), ["c"]);
        assert_eq!(world.read().keys(visible), ["c"]);
        let mut w = world.write(scope, None);
        w.set(settled_open, true);
        w.set(current, None);
        assert_eq!(w.keys(visible), ["c"]);
        w.set(settled_open, false);
        assert_eq!(w.len(visible), 0);
        assert_eq!(world.read().get_row(bridge.child_counts, &"a".into()), None);

        world.write(scope, None).set(query, " PROJECT ".into());
        assert_eq!(world.read().len(active), 0);
        assert_eq!(world.read().keys(settled), ["c"]);
        let mut renamed = archived.clone();
        Arc::make_mut(&mut renamed.catalog)
            .workspaces
            .get_mut("project")
            .unwrap()
            .name = "Renamed".into();
        bridge.apply(&mut world.write(scope, None), &archived, &renamed);
        assert_eq!(world.read().len(settled), 0);

        let mut w = world.write(scope, None);
        w.set(query, String::new());
        w.set(project, ProjectFilter::Unassigned);
        assert_eq!(w.keys(active), ["b", "a"]);
        assert_eq!(w.len(settled), 0);
        w.set(project, ProjectFilter::Workspace("project".into()));
        assert_eq!(w.keys(settled), ["c"]);

        let mut removed = renamed.clone();
        let threads = &mut Arc::make_mut(&mut removed.catalog).threads;
        threads.remove("a");
        threads.remove("c");
        bridge.apply(&mut w, &renamed, &removed);
        assert_eq!(w.keys(bridge.summaries), ["b"]);
        assert_eq!(w.len(settled), 0);
    }
}
