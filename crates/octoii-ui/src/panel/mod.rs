mod state;

use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size,
    headless::{TabsState, tabs::Activation, tabs::Orientation},
    icon_button,
    parts::button_part,
    separator,
};
use octoii_core::view::{DurableView, ViewAnchor, ViewKind, ViewTarget};
use octoii_runtime::{reactive::ThreadProjection, workspace::DiffScope};
use serde::{Deserialize, Serialize};

use crate::{
    App,
    design::popups::popover,
    shell::{ChromePadding, chrome_padding},
    views,
};

use state::{DurableRows, Tab, TerminalPresentation, builtin_tabs, close_tab, focus, selected};
pub(crate) use state::{
    PanelState, TabKey, active_context, open_changes, open_tab, open_target, open_view,
};

// Octara's persisted value tag includes this record's module path.
#[derive(Default, Deserialize, Serialize)]
struct ThreadTabs {
    tabs: Vec<TabKey>,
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
pub(super) struct SharedRows<T>(pub(super) Arc<DurableRows<T>>);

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

pub(super) fn durable_views(
    b: &mut BuildCx<'_>,
    threads: StateList<String, Arc<ThreadProjection>>,
    thread: &str,
) -> ReadSignal<Option<SharedRows<DurableView>>> {
    let row = threads.read_only().row(thread.to_owned());
    b.memo(move |r| {
        row.with(r, |thread| {
            thread.map(|thread| SharedRows(thread.views.clone()))
        })
    })
}

pub(crate) fn panel(b: &mut BuildCx<'_>, app: App) -> El {
    let chrome = chrome_padding(b);
    let toolbar_edges = b.memo(move |r| {
        let mut chrome = r.get(chrome);
        if !r.get(app.layout.compact)
            && (!r.get(app.layout.panel_filled) || r.get(app.layout.sidebar_open))
        {
            chrome.left = 0.0;
        }
        chrome
    });
    col()
        .test_id("right-panel")
        .label("Right panel")
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .bg(ColorToken::Surface)
        .on_command("navigation.back", move |w| {
            if w.get(app.layout.compact) {
                w.set(app.layout.panel_open, false);
            }
        })
        .child(keyed(
            move |r| r.get(app.layout.current).unwrap_or_default(),
            move |b, thread| {
                if thread.is_empty() {
                    row()
                        .window_drag_region(true)
                        .style_with(move |r, style| {
                            let chrome = r.get(toolbar_edges);
                            style.pl(chrome.left).pr(chrome.right).min_h(chrome.bottom)
                        })
                        .child(views::status("Select a thread to open its views."))
                } else {
                    thread_panel(b, app, thread.clone(), toolbar_edges)
                }
            },
        ))
}

fn thread_panel(
    b: &mut BuildCx<'_>,
    app: App,
    thread: String,
    toolbar_edges: Memo<ChromePadding>,
) -> El {
    let thread_row = app.data.threads.read_only().row(thread.clone());
    let durable = b.memo(move |r| {
        thread_row.with(r, |thread| {
            thread.map(|thread| {
                (
                    SharedRows(thread.views.clone()),
                    SharedRows(thread.artifacts.clone()),
                )
            })
        })
    });
    let list_thread = thread.clone();
    let choices = b.derive_list(move |r| {
        let durable = r.get(durable);
        let (views, artifacts) = match &durable {
            Some((views, artifacts)) => (Some(views.0.as_ref()), Some(artifacts.0.as_ref())),
            None => (None, None),
        };
        app.layout
            .panel
            .visible_tabs(r, &list_thread, views, artifacts)
            .into_iter()
            .map(|tab| (tab.key.clone(), tab))
            .collect()
    });
    let read_thread = thread.clone();
    let write_thread = thread.clone();
    let active = b.memo(move |r| {
        let keys = r.keys(choices);
        selected(r, app, &read_thread, keys.iter())
    });
    let selection = b.binding(
        move |r| r.get(active),
        move |w, key| focus(w, app, &write_thread, key.as_ref()),
    );
    let control = TabsState::new(b, selection, Activation::Automatic, Orientation::Horizontal);
    let open = b.signal(false);
    let compact = app.layout.compact;
    let strip_thread = thread.clone();
    let menu_thread = thread.clone();
    let panel_thread = thread.clone();
    let empty_thread = Arc::<str>::from(thread);
    col()
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .child(
            row()
                .test_id("panel-toolbar")
                .window_drag_region(true)
                .align(AlignItems::Center)
                .gap(4)
                .style_with(move |r, style| {
                    let chrome = r.get(toolbar_edges);
                    style
                        .pl(8.0 + chrome.left)
                        .pr(8.0 + chrome.right)
                        .min_h(crate::design::tokens::PANEL_TOOLBAR_HEIGHT.max(chrome.bottom))
                })
                .shrink(0.0)
                .child(show(
                    move |r| r.get(compact),
                    move |_| {
                        icon_button(icons::ARROW_LEFT, "Back")
                            .test_id("panel-back")
                            .on_press(move |w| w.set(app.layout.panel_open, false))
                    },
                ))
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
                            panel_tab(b, app, &strip_thread, control, key, tab)
                        })),
                )
                .child(popover(
                    "panel-new-tab",
                    open.into(),
                    Placement::BELOW.fit(true),
                    icon_button(icons::PLUS, "New tab"),
                    move |_| opening_menu(app, &menu_thread, open),
                ))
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
                        "filled" => icon_button(icons::MINIMIZE_2, "Restore panel")
                            .test_id("panel-fill")
                            .on_press(move |w| w.set(app.layout.panel_filled, false)),
                        _ => icon_button(icons::MAXIMIZE_2, "Fill panel")
                            .test_id("panel-fill")
                            .on_press(move |w| w.set(app.layout.panel_filled, true)),
                    },
                ))
                .child(show(
                    move |r| !r.get(compact),
                    move |_| {
                        icon_button(icons::PANEL_RIGHT_CLOSE, "Hide panel")
                            .test_id("panel-hide")
                            .tooltip("Hide panel (⌘⌥B)")
                            .on_press(move |w| w.set(app.layout.panel_open, false))
                    },
                )),
        )
        .child(separator())
        .child(show(
            move |r| r.len(choices) == 0,
            move |_| empty_panel(app, &empty_thread),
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
                            .test_id(format!("panel-body-{key}"))
                            .child(show(
                                move |r| control.is_selected(r, &visible),
                                move |b| views::render(b, app, &thread, &content),
                            )),
                        key.clone(),
                    )
                })),
        )
}

fn empty_panel(app: App, thread: &Arc<str>) -> El {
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
                .children(builtin_tabs().into_iter().map(|tab| {
                    let thread = thread.clone();
                    let id = format!("panel-empty-{}", tab.key);
                    tab_action(&tab, Size::Sm, ButtonVariant::Secondary)
                        .test_id(id)
                        .on_press(move |w| open_tab(w, app, &thread, tab.key.clone()))
                })),
        )
}

fn panel_tab(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    control: TabsState<TabKey>,
    key: &TabKey,
    tab: RowSignal<TabKey, Tab>,
) -> El {
    let kind = tab.clone();
    let caption = tab.clone();
    let current = key.clone();
    let close_visible = key.clone();
    let hovered = b.signal(false);
    let close = key.clone();
    let close_key = key.clone();
    let owner = thread.to_owned();
    let close_owner = owner.clone();
    let tab_button = button_part(
        row()
            .gap(5)
            .child(keyed(
                move |r| kind.with(r, |tab| tab.map_or("surface", |tab| kind_name(tab.kind))),
                move |_, name| icon(kind_icon(name)).size(13).shrink(0.).a11y_hidden(),
            ))
            .child(
                text(bind(move |r| {
                    caption.with(r, |tab| {
                        tab.map(|tab| tab.label.clone()).unwrap_or_default()
                    })
                }))
                .min_w(0)
                .text_overflow(TextOverflow::Ellipsis),
            ),
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .min_w(42)
    .max_w(132)
    .test_id(format!("panel-tab-{key}"))
    .style_with(move |r, style| {
        let curve = if r.get(app.appearance.reduce_motion) {
            Curve::Instant
        } else {
            Spring::SNAP.into()
        };
        style.style(StyleProp::ColorMotion(curve))
    })
    .on_key(move |w, key| {
        if key.key == Key::Delete {
            close_tab(w, app, &close_owner, &close_key);
            return true;
        }
        false
    });
    row()
        .align(AlignItems::Center)
        .shrink(0.)
        .rounded(RadiusToken::Md)
        .on_hover_change(move |w, hovering| {
            w.set_if_changed(hovered, hovering);
        })
        .style_with(move |r, style| {
            if control.is_selected(r, &current) {
                style.bg(ColorToken::SurfacePressed)
            } else {
                style
            }
        })
        .child(control.tab(tab_button, key.clone()))
        .child(
            icon_button(icons::X, "Close tab")
                .tab_index(-1)
                .size(22)
                .style_with(move |r, style| {
                    let show = r.get(hovered) || control.is_selected(r, &close_visible);
                    style.opacity(if show { 1.0 } else { 0.0 })
                })
                .when(When::Touch, |style| style.opacity(1.0))
                .test_id(format!("panel-close-{key}"))
                .label(bind(move |r| {
                    tab.with(r, |tab| {
                        tab.map(|tab| format!("Close {}", tab.label))
                            .unwrap_or_default()
                    })
                }))
                .on_press(move |w| close_tab(w, app, &owner, &close)),
        )
}

fn opening_menu(app: App, thread: &str, open: Signal<bool>) -> El {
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
            open_tab(w, app, &shortcut_thread, builtin_tabs()[index].key.clone());
            true
        })
        .children(builtin_tabs().into_iter().map(|tab| {
            let thread = open_thread.clone();
            let key = tab.key.clone();
            tab_action(&tab, Size::Md, ButtonVariant::Ghost)
                .justify(JustifyContent::Start)
                .test_id(format!("panel-open-{key}"))
                .on_press(move |w| {
                    w.set(open, false);
                    open_tab(w, app, &thread, key.clone());
                })
        }))
}

fn tab_action(tab: &Tab, size: Size, appearance: ButtonVariant) -> El {
    button_part(
        row()
            .gap(7)
            .child(icon(kind_icon(kind_name(tab.kind))).size(14).a11y_hidden())
            .child(text(tab.label.clone())),
        size,
        appearance,
    )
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
    fn durable_views_keep_collectors_idle_during_live_updates() {
        let mut runtime = AppRuntime::new(|_, _| unreachable!());
        let thread = "thread".to_owned();
        let runs = Rc::new(Cell::new(0));
        let (threads, choices) = runtime
            .build(|b| {
                let threads =
                    b.list_from([(thread.clone(), Arc::new(ThreadProjection::default()))]);
                let views = durable_views(b, threads, &thread);
                let state = PanelState::new(b);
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
