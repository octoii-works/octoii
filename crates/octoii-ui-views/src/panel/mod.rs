mod state;

use std::{collections::BTreeMap, sync::Arc};

use octara::{prelude::*, tw};
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, PopupOptions, Size,
    headless::{TabsState, tabs::Activation, tabs::Orientation},
    icon_button,
    parts::button_part,
    popover, separator,
};
use octoii_client::{reactive::ThreadProjection, workspace::DiffScope};
use octoii_core::view::{DurableView, ViewAnchor, ViewKind, ViewTarget};
use octoii_ui_core::{App, design::tokens::PANEL_TOOLBAR_HEIGHT, state::ChromePadding};
use serde::{Deserialize, Serialize};

use crate::{provide_prose, views};

pub(crate) use state::open_target;
pub use state::{
    BUILTIN_TABS, PanelState, TabKey, active_context, open_changes, open_peek, open_tab, open_view,
};
use state::{Tab, TerminalPresentation, close_tab, focus, selected};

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
                    provide_prose(b, app, thread);
                    thread_panel(b, app, panel, thread.clone(), toolbar_edges)
                }
            },
        ))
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
    let choices = b.derive_list(move |r| {
        let durable = r.get(durable);
        let (views, artifacts) = match &durable {
            Some((views, artifacts)) => (Some(views.0.as_ref()), Some(artifacts.0.as_ref())),
            None => (None, None),
        };
        panel
            .visible_tabs(r, &list_thread, views, artifacts)
            .into_iter()
            .map(|tab| (tab.key.clone(), tab))
            .collect()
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
                        .min_h(PANEL_TOOLBAR_HEIGHT.max(chrome.bottom))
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
                        .child(each(choices, move |_, key, tab| {
                            panel_tab(app, panel, &strip_thread, control, key, tab)
                        })),
                )
                .child(popover(
                    b,
                    "panel-new-tab",
                    open.into(),
                    PopupOptions::default().placement(Placement::BELOW.fit(true)),
                    icon_button(icons::PLUS, "New tab"),
                    move |_| opening_menu(app, panel, &menu_thread, open),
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
                            .tooltip("Hide panel (⌘\\)")
                            .on_press(move |w| w.set(app.layout.panel_open, false))
                    },
                )),
        )
        .child(separator())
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
    app: App,
    panel: PanelState,
    thread: &str,
    control: TabsState<TabKey>,
    key: &TabKey,
    tab: RowSignal<Tab>,
) -> El {
    let current = key.clone();
    let close_visible = key.clone();
    let close = key.clone();
    let close_key = key.clone();
    let owner = thread.to_owned();
    let close_owner = owner.clone();
    let tab_button = button_part(
        row()
            .gap(5)
            .child(keyed(
                move |r| {
                    r.try_with(tab, |tab| kind_name(tab.kind))
                        .unwrap_or("surface")
                },
                move |_, name| icon(kind_icon(name)).size(13).shrink(0.).a11y_hidden(),
            ))
            .child(
                text(bind(move |r| {
                    r.try_with(tab, |tab| tab.label.clone()).unwrap_or_default()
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
            close_tab(w, app, panel, &close_owner, &close_key);
            return true;
        }
        false
    });
    row()
        .align(AlignItems::Center)
        .shrink(0.)
        .rounded(RadiusToken::Md)
        .group("tab")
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
                .tw(tw!("opacity-0 group-hover/tab:opacity-100"))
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
        )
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

fn tab_action(label: &str, kind: ViewKind, size: Size, appearance: ButtonVariant) -> El {
    button_part(
        row()
            .gap(7)
            .child(icon(kind_icon(kind_name(kind))).size(14).a11y_hidden())
            .child(text(label)),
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
