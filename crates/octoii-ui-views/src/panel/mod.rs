mod state;

use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;
use octara::runtime::task::WorkPriority;
#[cfg(test)]
use octara_kit::headless::Sortable;
use octara_kit::icons;
use octoii_client::{reactive::ThreadProjection, workspace::DiffScope};
use octoii_core::view::{DurableView, ViewAnchor, ViewTarget};
use octoii_ui_core::{
    App,
    design::{
        keyed_by,
        menus::{ChoiceItem, ChoiceMenu},
        navigation::{HistoryDirection, history_button},
        primitives::{ActionButton, IconAction, Pill},
        scaffolds::ToolPaneScaffold,
    },
    state::ChromePadding,
};
use serde::{Deserialize, Serialize};

use crate::{provide_prose, views};

#[cfg(test)]
use state::Tab;
pub(crate) use state::open_target;
pub use state::{
    BUILTIN_TABS, PanelState, TabKey, active_context, browser_is_active, open_changes, open_peek,
    open_tab, open_view,
};
pub(crate) use state::{DiffLayout, close_tab};
use state::{TerminalPresentation, selected};

// Octara's persisted value tag includes this record's module path.
#[derive(Default, Deserialize, Serialize)]
struct ThreadTabs {
    tabs: Vec<TabKey>,
    #[serde(default)]
    tab_order: Vec<TabKey>,
    dismissed: BTreeMap<String, u64>,
    targets: Vec<ViewTarget>,
    change_scope: Option<DiffScope>,
    change_path: Option<String>,
    file: Option<String>,
    browser_url: Option<String>,
    focused: Option<TabKey>,
    #[serde(skip)]
    anchors: BTreeMap<TabKey, ViewAnchor>,
    #[serde(skip)]
    terminals: BTreeMap<TabKey, TerminalPresentation>,
}

/// Live deltas replace the thread projection while sharing its durable maps.
pub struct SharedRows<T>(pub Arc<BTreeMap<String, Arc<T>>>);

impl<T> Clone for SharedRows<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> PartialEq for SharedRows<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub fn durable_views(
    b: &mut BuildCx<'_>,
    threads: StateList<String, Arc<ThreadProjection>>,
    thread: &str,
) -> ReadSignal<Option<SharedRows<DurableView>>> {
    let row = b.row_signal(threads, thread.to_owned());
    b.memo(move |r| r.try_with(row, |thread| SharedRows(thread.views.clone())))
}

pub fn panel(b: &mut BuildCx<'_>, app: App) -> El {
    let panel = PanelState::from_context(b);
    let drawer_thread = drawer_thread(b, app);
    let toolbar_edges = b.memo(move |r| {
        let mut chrome = r.get(app.layout.chrome_padding);
        if !r.get(app.layout.compact)
            && (!r.get(app.layout.panel_filled) || r.get(app.layout.sidebar_open))
        {
            chrome.left = 0.0;
        }
        chrome
    });
    col()
        .test_id("right-panel")
        .id("workbench-panel-route-focus")
        .focusable()
        .tab_index(-1)
        .label("Workbench pane")
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .on_command("navigation.back", move |w| {
            if w.get(app.layout.compact) && w.get(app.layout.panel_open) {
                close_panel(w, app);
            }
        })
        .child(keyed(
            move |r| r.get(drawer_thread).unwrap_or_default(),
            move |b, thread| {
                if thread.is_empty() {
                    ToolPaneScaffold::new(
                        row()
                            .align(AlignItems::Center)
                            .gap_2()
                            .child(compact_history(app))
                            .child(Pill::chrome("Views")),
                        views::status("Select a thread to open its views."),
                    )
                    .always_show_header(true)
                    .build(b)
                } else {
                    thread_panel(b, app, panel, thread.clone(), toolbar_edges)
                }
            },
        ))
}

fn drawer_thread(b: &mut BuildCx<'_>, app: App) -> ReadSignal<Option<String>> {
    let prepared = b.sample(app.layout.current);
    let prepared = b.signal(prepared);
    b.watch(
        move |r| (r.get(app.layout.current), r.get(app.layout.panel_open)),
        move |w, (thread, open), _| {
            if *open {
                w.set_if_changed(prepared, thread.clone());
            } else if w.get(prepared) != *thread {
                let thread = thread.clone();
                w.spawn_at(
                    WorkPriority::P2,
                    "Prepare workbench pane",
                    move |task| async move {
                        task.write(move |w| {
                            if w.get(app.layout.current) == thread {
                                w.set_if_changed(prepared, thread);
                            }
                        });
                    },
                );
            }
        },
    );
    b.memo(move |r| {
        if r.get(app.layout.panel_open) {
            r.get(app.layout.current)
        } else {
            r.get(prepared)
        }
    })
}

fn close_panel(w: &mut WriteCx<'_>, app: App) {
    w.set(app.layout.panel_open, false);
    w.set(app.layout.panel_filled, false);
    w.request_command_after_commit("workbench.focus-conversation");
}

fn compact_history(app: App) -> View {
    show(
        move |r| r.get(app.layout.compact),
        move |_| {
            row()
                .role(Role::Navigation)
                .label("Navigation history")
                .shrink(0.0)
                .child((
                    history_button(app.layout.workspace, HistoryDirection::Back, move |w, _| {
                        close_panel(w, app);
                    })
                    .test_id("panel-back"),
                    history_button(
                        app.layout.workspace,
                        HistoryDirection::Forward,
                        move |w, step| {
                            app.travel(w, step);
                        },
                    )
                    .test_id("panel-forward"),
                ))
        },
    )
}

#[cfg(test)]
fn sortable_tabs(
    b: &mut BuildCx<'_>,
    panel: PanelState,
    thread: String,
    tabs: impl FnMut(&mut ReadCx<'_>) -> Vec<Tab> + 'static,
) -> (StateList<TabKey, Tab>, Sortable<TabKey, Tab>) {
    let rows = b.list_from([]);
    b.watch(tabs, move |w, tabs, _| {
        w.reconcile_list(
            rows,
            tabs.iter()
                .cloned()
                .map(|tab| (tab.key.clone(), tab))
                .collect(),
        );
    });
    b.watch(
        move |r| r.keys(rows),
        move |w, keys, previous| {
            if previous.is_some_and(|previous| {
                previous.len() == keys.len() && keys.iter().all(|key| previous.contains(key))
            }) {
                panel.set_tab_order(w, &thread, keys.clone());
                w.notify_module(HapticToken::Selection);
            }
        },
    );
    (rows, Sortable::new(b, rows, DropAxis::Horizontal))
}

fn thread_panel(
    b: &mut BuildCx<'_>,
    app: App,
    panel: PanelState,
    thread: String,
    toolbar_edges: Memo<ChromePadding>,
) -> El {
    let thread_row = b.row_signal(app.data.threads, thread.clone());
    let durable = b.memo(move |r| {
        r.try_with(thread_row, |thread| {
            (
                SharedRows(thread.views.clone()),
                SharedRows(thread.artifacts.clone()),
            )
        })
    });
    let list_thread = thread.clone();
    let visible_tabs = b.memo(move |r| {
        let durable = r.get(durable);
        let (views, artifacts) = match &durable {
            Some((views, artifacts)) => (Some(views.0.as_ref()), Some(artifacts.0.as_ref())),
            None => (None, None),
        };
        panel.visible_tabs(r, &list_thread, views, artifacts)
    });
    let read_thread = thread.clone();
    let active = b.memo(move |r| {
        let tabs = r.get(visible_tabs);
        let keys = tabs.iter().map(|t| t.key.clone()).collect::<Vec<_>>();
        selected(r, app, panel, &read_thread, keys.iter())
    });

    // Build reactive ChoiceMenu items: built-in views + any open dynamic views/artifacts.
    let switcher_items = b.memo(move |r| {
        let mut items = Vec::new();
        for (key, label, _) in BUILTIN_TABS {
            items.push(ChoiceItem::new(key, label));
        }
        let tabs = r.get(visible_tabs);
        for tab in tabs {
            if !BUILTIN_TABS.iter().any(|(k, _, _)| *k == tab.key) {
                items.push(ChoiceItem::new(tab.key, tab.label).group("Open views"));
            }
        }
        items
    });

    let active_label = b.memo(move |r| {
        let current = r.get(active);
        let tabs = r.get(visible_tabs);
        if let Some(key) = current {
            if let Some(tab) = tabs.iter().find(|t| t.key == key) {
                return tab.label.clone();
            }
            if let Some((_, label, _)) = BUILTIN_TABS.iter().find(|(k, _, _)| *k == key) {
                return (*label).to_owned();
            }
        }
        "Views".to_owned()
    });

    let switch_thread = thread.clone();
    let switch_selection = b.binding(
        move |r| r.get(active),
        move |w, chosen: Option<TabKey>| {
            if let Some(key) = chosen {
                open_tab(w, app, panel, &switch_thread, key);
            }
        },
    );

    let switcher = row()
        .test_id("panel-toolbar")
        .align(AlignItems::Center)
        .gap_2()
        .style_with(move |r, style| {
            let chrome = r.get(toolbar_edges);
            style.pl(chrome.left)
        })
        .child(compact_history(app))
        .child(
            ChoiceMenu::reactive(
                "panel-view-switcher",
                "Switch view",
                move |_| {
                    Pill::chrome(bind(move |r| r.get(active_label)))
                        .trailing_icon(icons::CARET_DOWN)
                        .test_id("panel-switcher-trigger")
                        .build()
                },
                switcher_items,
                switch_selection,
            )
            .placement(Placement::BELOW.align(Align::Start).fit(true))
            .width(200.0)
            .build(b),
        );

    let compact = app.layout.compact;
    let actions = row()
        .align(AlignItems::Center)
        .gap_1()
        .child(keyed(
            move |r| {
                if r.get(compact) {
                    "compact"
                } else if r.get(app.layout.panel_filled) {
                    "filled"
                } else {
                    "normal"
                }
            },
            move |_, state| match *state {
                "compact" => el(),
                "filled" => IconAction::ghost(icons::ARROWS_IN_SIMPLE, "Restore pane")
                    .size(26.0)
                    .test_id("panel-fill")
                    .on_press(move |w| w.set(app.layout.panel_filled, false))
                    .build(),
                _ => IconAction::ghost(icons::ARROWS_OUT_SIMPLE, "Zoom pane")
                    .size(26.0)
                    .test_id("panel-fill")
                    .on_press(move |w| w.set(app.layout.panel_filled, true))
                    .build(),
            },
        ))
        .child(
            IconAction::ghost(icons::X, "Close pane")
                .size(26.0)
                .test_id("panel-close")
                .on_press(move |w| close_panel(w, app)),
        );

    let panel_thread = thread.clone();
    let empty_thread = Arc::<str>::from(thread);
    let body = col().size(rel(1.0)).min_w(0).min_h(0).child(keyed_by(
        "panel-active-view",
        move |r| {
            if !r.get(app.layout.panel_open) {
                return None;
            }
            r.get(active)
        },
        move |b, current| match current {
            None => empty_panel(app, panel, &empty_thread),
            Some(key) => {
                provide_prose(b, app, &panel_thread);
                col()
                    .test_id(format!("panel-body-{key}"))
                    .role(Role::Group)
                    .label("Active workbench view")
                    .focusable()
                    .tab_index(-1)
                    .size(rel(1.0))
                    .min_w(0)
                    .min_h(0)
                    .contain_content()
                    .child(views::render(b, app, &panel_thread, key))
            }
        },
    ));

    ToolPaneScaffold::new(switcher, body)
        .actions(actions)
        .always_show_header(true)
        .build(b)
        .on_command("workbench.focus-active-pane", move |w| {
            if let Some(key) = w.get(active) {
                w.focus(&format!("panel-body-{key}"));
            }
        })
}

fn empty_panel(app: App, panel: PanelState, thread: &Arc<str>) -> El {
    col()
        .test_id("panel-empty")
        .align(AlignItems::Center)
        .gap(8)
        .grow(1.)
        .justify(JustifyContent::Center)
        .child(views::status("No view open"))
        .child(
            row()
                .wrap(FlexWrap::Wrap)
                .justify(JustifyContent::Center)
                .gap(6)
                .p(8)
                .children(BUILTIN_TABS.into_iter().map(|(key, label, _kind)| {
                    let thread = thread.clone();
                    ActionButton::subtle(label)
                        .test_id(format!("panel-empty-{key}"))
                        .on_press(move |w| open_tab(w, app, panel, &thread, key.clone()))
                })),
        )
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use octara::AppRuntime;
    use octoii_core::view::{SurfaceContent, ViewPayload};

    use super::*;

    #[test]
    fn sorting_panel_rows_updates_only_the_owning_thread_order() {
        let mut runtime = AppRuntime::new(|_, _| unreachable!());
        let views = Arc::new(BTreeMap::from(["a", "b"].map(|id| {
            (
                id.to_owned(),
                Arc::new(DurableView {
                    id: id.into(),
                    title: id.into(),
                    revision: 1,
                    open: true,
                    content: ViewPayload::Surface(SurfaceContent::Checklist { items: Vec::new() }),
                }),
            )
        })));
        let first = TabKey::View("a".into());
        let second = TabKey::View("b".into());
        let (panel, rows, sorter) = runtime
            .build(|b| {
                let panel = PanelState::bind(b);
                let views = views.clone();
                let (rows, sorter) = sortable_tabs(b, panel, "owner".into(), move |r| {
                    panel.visible_tabs(r, "owner", Some(&views), None)
                });
                (panel, rows, sorter)
            })
            .unwrap();
        runtime
            .update(None, |w| {
                assert_eq!(w.keys(rows), [first.clone(), second.clone()]);
                assert!(sorter.move_item(w, &first, &second, DropPosition::After));
            })
            .unwrap();
        runtime
            .update(None, |w| {
                for (thread, expected) in
                    [("owner", [&second, &first]), ("other", [&first, &second])]
                {
                    let tabs = w.read(|r| panel.visible_tabs(r, thread, Some(&views), None));
                    assert!(tabs.iter().map(|tab| &tab.key).eq(expected));
                }
            })
            .unwrap();
    }

    #[test]
    fn durable_views_keep_collectors_idle_during_live_updates() {
        let mut runtime = AppRuntime::new(|_, _| unreachable!());
        let thread = "thread".to_owned();
        let runs = Rc::new(Cell::new(0));
        let (threads, choices) = runtime
            .build(|b| {
                let threads =
                    b.list_from([(thread.clone(), Arc::new(ThreadProjection::default()))]);
                let views = durable_views(b, threads, &thread);
                let state = PanelState::bind(b);
                let owner = thread.clone();
                let runs = runs.clone();
                let choices = b.derive_list(move |r| {
                    runs.set(runs.get() + 1);
                    let views = r.get(views);
                    state
                        .visible_tabs(
                            r,
                            &owner,
                            views.as_ref().map(|views| views.0.as_ref()),
                            None,
                        )
                        .into_iter()
                        .map(|tab| (tab.key.clone(), tab))
                        .collect()
                });
                (threads, choices)
            })
            .unwrap();
        let key = TabKey::View("checklist".into());
        runtime
            .update(None, |w| {
                w.update_row(threads, &thread, |thread| {
                    let view = DurableView {
                        id: "checklist".into(),
                        title: "Checks".into(),
                        revision: 1,
                        open: true,
                        content: ViewPayload::Surface(SurfaceContent::Checklist {
                            items: Vec::new(),
                        }),
                    };
                    let thread = Arc::make_mut(thread);
                    Arc::make_mut(&mut thread.views).insert(view.id.clone(), Arc::new(view));
                });
                assert_eq!(w.get_row(choices, &key).unwrap().label, "Checks");
            })
            .unwrap();
        assert_eq!(runs.get(), 2);

        for _ in 0..256 {
            runtime
                .update(None, |w| {
                    w.update_row(threads, &thread, |thread| {
                        let mut next = thread.as_ref().clone();
                        next.committed_watermark += 1;
                        *thread = Arc::new(next);
                    });
                    assert_eq!(w.get_row(choices, &key).unwrap().label, "Checks");
                })
                .unwrap();
        }
        assert_eq!(runs.get(), 2);
    }
}
