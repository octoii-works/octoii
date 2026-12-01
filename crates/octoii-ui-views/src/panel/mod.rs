mod state;

use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;
use octara::runtime::task::WorkPriority;
use octara_headless::{
    Sortable, TabsState,
    nav::tabs::{Activation, Orientation},
};
use octara_icons as icons;
use octara_kit::{Button, ButtonVariant, PopoverState, Size, button, icon_button, popover};
use octoii_client::{reactive::ThreadProjection, workspace::DiffScope};
use octoii_core::view::{DurableView, ViewAnchor, ViewKind, ViewTarget};
use octoii_ui_core::{
    App,
    design::{
        navigation::{HistoryDirection, history_button},
        tokens::HEADER_HEIGHT,
        workbench::HAIRLINE,
    },
    state::ChromePadding,
};
use serde::{Deserialize, Serialize};

use crate::{provide_prose, views};

pub(crate) use state::open_target;
pub use state::{
    BUILTIN_TABS, PanelState, TabKey, active_context, browser_is_active, open_changes, open_peek,
    open_tab, open_view,
};
pub(crate) use state::{DiffLayout, close_tab};
use state::{Tab, TerminalPresentation, focus, selected};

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
        .label("Workbench drawer")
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
                    row()
                        .window_drag_region(true)
                        .align(AlignItems::Center)
                        .style_with(move |r, style| {
                            let chrome = r.get(toolbar_edges);
                            style.pl(chrome.left).pr(chrome.right).min_h(chrome.bottom)
                        })
                        .child(compact_history(app))
                        .child(views::status("Select a thread to open its views."))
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
                    "Prepare workbench drawer",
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
    let (choices, sortable) = sortable_tabs(b, panel, thread.clone(), move |r| {
        let durable = r.get(durable);
        let (views, artifacts) = match &durable {
            Some((views, artifacts)) => (Some(views.0.as_ref()), Some(artifacts.0.as_ref())),
            None => (None, None),
        };
        panel.visible_tabs(r, &list_thread, views, artifacts)
    });
    let read_thread = thread.clone();
    let write_thread = thread.clone();
    let active = b.memo(move |r| {
        let keys = r.keys(choices);
        selected(r, app, panel, &read_thread, keys.iter())
    });
    let selection = b.binding(
        move |r| r.get(active),
        move |w, key| focus(w, app, panel, &write_thread, key.as_ref()),
    );
    let control = TabsState::new(b, selection, Activation::Automatic, Orientation::Horizontal);
    let open = b.signal(false);
    b.watch(
        move |r| r.get(app.layout.panel_open),
        move |w, visible, _| {
            if !*visible {
                w.set_if_changed(open, false);
            }
        },
    );
    let popup = PopoverState::new(b, open);
    let compact = app.layout.compact;
    let strip_thread = thread.clone();
    let menu_thread = thread.clone();
    let panel_thread = thread.clone();
    let empty_thread = Arc::<str>::from(thread);
    col()
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .on_command("workbench.focus-active-pane", move |w| {
            if let Some(key) = w.get(active) {
                w.focus(&format!("panel-body-{key}"));
            }
        })
        .child(
            row()
                .test_id("panel-toolbar")
                .window_drag_region(true)
                .align(AlignItems::Center)
                .gap(4)
                .border_b(1.0)
                .border_color(HAIRLINE)
                .style_with(move |r, style| {
                    let chrome = r.get(toolbar_edges);
                    style
                        .pl(8.0 + chrome.left)
                        .pr(8.0 + chrome.right)
                        .min_h(HEADER_HEIGHT.max(chrome.bottom))
                })
                .shrink(0.0)
                .child(compact_history(app))
                .child(
                    control
                        .list(
                            row()
                                .test_id("panel-tabs")
                                .label("Panel tabs")
                                .align(AlignItems::Center)
                                .min_w(0)
                                .overflow_x(Overflow::Scroll)
                                .gap(4),
                        )
                        .child(each(choices, move |b, key, tab| {
                            panel_tab(b, app, &strip_thread, control, sortable, key, tab)
                        })),
                )
                .child(
                    popover(popup)
                        .test_id("panel-new-tab")
                        .placement(Placement::BELOW.fit(true))
                        .trigger(icon_button(icons::PLUS).label("New tab").build())
                        .content(move |_| opening_menu(app, panel, &menu_thread, open)),
                )
                .child(spacer())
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
                        "filled" => icon_button(icons::MINIMIZE_2)
                            .label("Restore panel")
                            .test_id("panel-fill")
                            .on_press(move |w| w.set(app.layout.panel_filled, false))
                            .build(),
                        _ => icon_button(icons::MAXIMIZE_2)
                            .label("Fill panel")
                            .test_id("panel-fill")
                            .on_press(move |w| w.set(app.layout.panel_filled, true))
                            .build(),
                    },
                ))
                .child(show(
                    move |r| !r.get(compact),
                    move |_| {
                        icon_button(icons::PANEL_RIGHT_CLOSE)
                            .label("Hide panel")
                            .test_id("panel-hide")
                            .tooltip("Hide panel (⌘\\)")
                            .on_press(move |w| close_panel(w, app))
                    },
                )),
        )
        .child(show(
            move |r| r.len(choices) == 0,
            move |_| empty_panel(app, panel, &empty_thread),
        ))
        .child(
            control
                .panels(col().grow(1.0).basis(0).min_h(0).min_w(0))
                .child(each(choices, move |_, key, _| {
                    let thread = panel_thread.clone();
                    let visible = key.clone();
                    let content = key.clone();
                    control.panel(
                        col()
                            .size(rel(1.0))
                            .min_h(0)
                            .min_w(0)
                            .contain_content()
                            .child(show(
                                move |r| {
                                    r.get(app.layout.panel_open) && control.is_selected(r, &visible)
                                },
                                move |b| {
                                    provide_prose(b, app, &thread);
                                    col()
                                        .test_id(format!("panel-body-{content}"))
                                        .role(Role::Group)
                                        .label("Active workbench view")
                                        .focusable()
                                        .tab_index(-1)
                                        .size(rel(1.0))
                                        .min_w(0)
                                        .min_h(0)
                                        .child(views::render(b, app, &thread, &content))
                                },
                            )),
                        key.clone(),
                    )
                })),
        )
}

fn empty_panel(app: App, panel: PanelState, thread: &Arc<str>) -> El {
    col()
        .test_id("panel-empty")
        .align(AlignItems::Center)
        .gap(4)
        .grow(1.)
        .justify(JustifyContent::Center)
        .child(views::status("No tabs open"))
        .child(
            row()
                .wrap(FlexWrap::Wrap)
                .justify(JustifyContent::Center)
                .gap(4)
                .p(8)
                .children(BUILTIN_TABS.into_iter().map(|(key, label, kind)| {
                    let thread = thread.clone();
                    tab_action(label, kind, Size::Sm, ButtonVariant::Secondary)
                        .test_id(format!("panel-empty-{key}"))
                        .on_press(move |w| open_tab(w, app, panel, &thread, key.clone()))
                })),
        )
}

fn panel_tab(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    control: TabsState<TabKey>,
    sortable: Sortable<TabKey, Tab>,
    key: &TabKey,
    tab: RowSignal<Tab>,
) -> El {
    let panel = PanelState::from_context(b);
    let close_visible = key.clone();
    let close = key.clone();
    let close_key = key.clone();
    let owner = thread.to_owned();
    let close_owner = owner.clone();
    let label =
        move |r: &mut ReadCx<'_>| r.try_with(tab, |tab| tab.label.clone()).unwrap_or_default();
    let tab_root = button(bind(label))
        .sm()
        .ghost()
        .style_content(|style| style.gap(5).min_w(42).max_w(132))
        .style_label(|style| {
            style
                .min_w(0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis)
        })
        .leading(keyed(
            move |r| {
                r.try_with(tab, |tab| kind_name(tab.kind))
                    .unwrap_or("surface")
            },
            move |_, name| icon(kind_icon(name)).size(13).shrink(0.),
        ))
        .label(bind(label))
        .build()
        .px(6)
        .py(0)
        .shrink(0.)
        .min_h(26)
        .rounded(0)
        .group("tab")
        .test_id(format!("panel-tab-{key}"))
        .when(State::SELECTED, |style| {
            style.bg(ColorToken::Text.alpha(0.012))
        })
        .on_key(move |w, key| {
            if key.key == Key::Delete {
                close_tab(w, app, panel, &close_owner, &close_key);
                return true;
            }
            false
        })
        .child(
            icon_button(icons::X)
                .label("Close tab")
                .size(22)
                .opacity(0.0)
                .build()
                .tab_index(-1)
                .group_hover("tab", |style| style.opacity(1.0))
                .style_with(move |r, style| {
                    if control.is_selected(r, &close_visible) {
                        style.opacity(1.0)
                    } else {
                        style
                    }
                })
                .when(When::Touch, |style| style.opacity(1.0))
                .test_id(format!("panel-close-{key}"))
                .label(bind(move |r| {
                    r.try_with(tab, |tab| format!("Close {}", tab.label))
                        .unwrap_or_default()
                }))
                .on_press(move |w| close_tab(w, app, panel, &owner, &close)),
        );
    sortable.item(b, control.tab(tab_root, key.clone()), key)
}

fn opening_menu(app: App, panel: PanelState, thread: &str, open: Signal<bool>) -> El {
    let open_thread = Arc::<str>::from(thread);
    let shortcut_thread = open_thread.clone();
    col()
        .label("New tab")
        .min_w(172)
        .gap(2)
        .on_key(move |w, event| {
            let Key::Char(letter) = event.key else {
                return false;
            };
            if !event.modifiers.is_empty() {
                return false;
            }
            let Some(index) = "cftbsa".find(letter.to_ascii_lowercase()) else {
                return false;
            };
            w.set(open, false);
            open_tab(
                w,
                app,
                panel,
                &shortcut_thread,
                BUILTIN_TABS[index].0.clone(),
            );
            true
        })
        .children(BUILTIN_TABS.into_iter().map(|(key, label, kind)| {
            let thread = open_thread.clone();
            tab_action(label, kind, Size::Md, ButtonVariant::Ghost)
                .justify(JustifyContent::Start)
                .test_id(format!("panel-open-{key}"))
                .on_press(move |w| {
                    w.set(open, false);
                    open_tab(w, app, panel, &thread, key.clone());
                })
        }))
}

fn tab_action(label: &str, kind: ViewKind, size: Size, appearance: ButtonVariant) -> Button {
    button(label)
        .control_size(size)
        .variant(appearance)
        .style_content(|style| style.gap(7))
        .leading(icon(kind_icon(kind_name(kind))).size(14))
}

fn kind_name(kind: ViewKind) -> &'static str {
    match kind {
        ViewKind::Diff => "diff",
        ViewKind::File => "file",
        ViewKind::Terminal => "terminal",
        ViewKind::Browser => "browser",
        ViewKind::Surface => "surface",
        ViewKind::Artifact => "artifact",
    }
}

fn kind_icon(name: &str) -> Icon {
    match name {
        "diff" => icons::FILE_DIFF,
        "file" => icons::FILES,
        "terminal" => icons::TERMINAL,
        "browser" => icons::GLOBE,
        "artifact" => icons::PACKAGE,
        _ => icons::LAYOUT_PANEL_TOP,
    }
    .into()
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
