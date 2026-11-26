use std::{
    cmp::Reverse,
    collections::BTreeMap,
    fmt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use octara::model::paint::IconShape;
use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size as KitSize, button_part,
    headless::{Choice, ContextMenuState, MenuState, PopoverState},
    icon_button, popover, search_field,
};
use octoii_core::{
    agent::AgentPhase,
    catalog::{ThreadStatus, ThreadSummary},
};
use octoii_runtime::reactive::PeerPath;

use crate::{
    App, Section,
    details::change_counts,
    shell::chrome_padding,
    theme::{DIFF_ADDED, DIFF_REMOVED, POPOVER, SELECTED, SIDEBAR},
};

pub(crate) fn sidebar(b: &mut BuildCx<'_>, app: App) -> El {
    let query = b.signal(String::new());
    let filter = b.signal(ProjectFilter::All);
    let settled_open = b.signal(false);
    b.watch(
        move |r| r.with(query, |query| !query.trim().is_empty()),
        move |w, searching, _| {
            if *searching {
                w.set_if_changed(settled_open, true);
            }
        },
    );
    let threads = visible_threads(b, app, query, filter);
    let active = threads.filter(b, |shelf| *shelf == Shelf::Active);
    let settled = threads.filter(b, |shelf| *shelf == Shelf::Settled);
    let pending = b.memo(move |r| app.data.approvals(r).len());
    let children = b.memo(move |r| {
        r.with(app.data.catalog, |catalog| {
            let mut counts = BTreeMap::new();
            for thread in catalog.threads.values().filter(|thread| !thread.archived) {
                if let Some(parent) = &thread.parent_thread_id {
                    *counts.entry(parent.clone()).or_insert(0usize) += 1;
                }
            }
            counts
        })
    });
    let now = clock(b);

    col()
        .test_id("sidebar")
        .role(Role::Navigation)
        .label("Threads and navigation")
        .h(rel(1.0))
        .min_h(0.0)
        .min_w(0.0)
        .px(8.0)
        .bg(move |r: &mut ReadCx<'_>| {
            let tint = app.color(r, SIDEBAR);
            if matches!(app.window_material, WindowMaterial::Vibrancy(_)) && !r.get(app.compact) {
                tint.multiply_alpha(0.84)
            } else {
                tint
            }
        })
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
        .child(brand(b, app))
        .child(toolbar(b, app, query, filter))
        .child(active_filter(app, filter))
        .child(navigation(app, pending))
        .child(
            col()
                .test_id("sidebar-threads")
                .min_h(0.0)
                .grow(1.0)
                .overflow_y(Overflow::Scroll)
                .pt(6.0)
                .gap(2.0)
                .child(show(
                    move |r| r.len(threads) == 0,
                    move |_| {
                        quiet_text(app, move |r: &mut ReadCx<'_>| {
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
                .child(each(active, move |b, id, _| {
                    thread_row(b, app, id, now, children)
                }))
                .child(show(
                    move |r| r.len(settled) > 0,
                    move |_| settled_shelf(app, settled, settled_open, now, children),
                )),
        )
        .child(
            row()
                .test_id("sidebar-footer")
                .align(AlignItems::Center)
                .shrink(0.0)
                .gap(4.0)
                .pt(7.0)
                .pb(8.0)
                .child(
                    icon_button(icons::SETTINGS, "Settings")
                        .test_id("sidebar-settings")
                        .on_press(move |w| app.navigate(w, Section::Settings)),
                )
                .child(peers(b, app))
                .child(spacer().grow(1.0))
                .child(quick_navigation(b, app)),
        )
}

#[derive(Clone, Eq, PartialEq, Hash)]
enum ProjectFilter {
    All,
    Workspace(String),
    Unassigned,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shelf {
    Active,
    Settled,
}

impl fmt::Display for ProjectFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::Workspace(id) => write!(f, "project-{id}"),
            Self::Unassigned => f.write_str("unassigned"),
        }
    }
}

impl ProjectFilter {
    fn label(&self, r: &mut ReadCx<'_>, app: App) -> String {
        match self {
            Self::All => "All projects".into(),
            Self::Workspace(id) => r.with(app.data.catalog, |catalog| {
                catalog
                    .workspaces
                    .get(id)
                    .map_or_else(|| id.clone(), |project| project.name.clone())
            }),
            Self::Unassigned => "No project".into(),
        }
    }

    fn includes(&self, thread: &ThreadSummary) -> bool {
        match self {
            Self::All => true,
            Self::Workspace(id) => thread.workspace_id.as_ref() == Some(id),
            Self::Unassigned => thread.workspace_id.is_none(),
        }
    }
}

fn visible_threads(
    b: &mut BuildCx<'_>,
    app: App,
    query: Signal<String>,
    filter: Signal<ProjectFilter>,
) -> ReadList<String, Shelf> {
    b.derive_list(move |r| {
        let query = r.with(query, |query| query.trim().to_lowercase());
        let filter = r.get(filter);
        r.with(app.data.catalog, |catalog| {
            let mut threads = catalog
                .threads
                .values()
                .filter(|thread| {
                    if !filter.includes(thread) {
                        return false;
                    }
                    let project = thread
                        .workspace_id
                        .as_ref()
                        .and_then(|id| catalog.workspaces.get(id));
                    query.is_empty()
                        || thread_title(Some(thread)).to_lowercase().contains(&query)
                        || project
                            .is_some_and(|project| project.name.to_lowercase().contains(&query))
                })
                .collect::<Vec<_>>();
            threads.sort_by_key(|thread| {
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
                )
            });
            threads
                .into_iter()
                .map(|thread| {
                    let shelf = if thread.archived {
                        Shelf::Settled
                    } else {
                        Shelf::Active
                    };
                    (thread.id.clone(), shelf)
                })
                .collect()
        })
    })
}

fn toolbar(
    b: &mut BuildCx<'_>,
    app: App,
    query: Signal<String>,
    filter: Signal<ProjectFilter>,
) -> El {
    row()
        .test_id("sidebar-toolbar")
        .align(AlignItems::Center)
        .shrink(0.0)
        .gap(4.0)
        .pl(8.0)
        .pb(3.0)
        .child(
            search_field("sidebar-search", "Search threads", query.into(), |editor| {
                editor
                    .px(1.0)
                    .py(4.0)
                    .bg(Color::TRANSPARENT)
                    .border_color(Color::TRANSPARENT)
                    .text_size(13.0)
            })
            .min_w(0.0)
            .grow(1.0)
            .gap(5.0),
        )
        .child(project_filter(b, app, filter))
        .child(
            icon_button(icons::SQUARE_PEN, "New thread")
                .test_id("sidebar-new-thread")
                .tooltip("New thread  ⌘N")
                .on_press(|w| w.request_command("octoii.new")),
        )
}

fn project_filter(b: &mut BuildCx<'_>, app: App, filter: Signal<ProjectFilter>) -> El {
    let open = b.signal(false);
    let options = b.derive_list(move |r| {
        r.with(app.data.catalog, |catalog| {
            let mut options = catalog
                .workspaces
                .values()
                .map(|project| {
                    (
                        ProjectFilter::Workspace(project.id.clone()),
                        project.name.clone(),
                    )
                })
                .collect::<Vec<_>>();
            options.sort_by(|(_, left), (_, right)| left.cmp(right));
            options.insert(0, (ProjectFilter::All, "All projects".into()));
            if catalog
                .threads
                .values()
                .any(|thread| thread.workspace_id.is_none())
            {
                options.push((ProjectFilter::Unassigned, "No project".into()));
            }
            options
        })
    });
    let trigger = icon_button(icons::LIST_FILTER, "Filter by project")
        .selected(move |r: &mut ReadCx<'_>| r.get(filter) != ProjectFilter::All)
        .bg(move |r: &mut ReadCx<'_>| {
            if r.get(filter) == ProjectFilter::All {
                Color::TRANSPARENT
            } else {
                app.color(r, SELECTED)
            }
        });
    popover(
        "sidebar-filter",
        open.into(),
        Placement::BELOW.align(Align::End).fit(true),
        trigger,
        move |_| {
            col()
                .min_w(168.0)
                .max_w(224.0)
                .max_h(280.0)
                .overflow_y(Overflow::Scroll)
                .child(each(options, move |_, key, name| {
                    let select = key.clone();
                    let current = key.clone();
                    quiet_button(
                        app,
                        text(move |r: &mut ReadCx<'_>| {
                            name.with(r, |name| name.cloned().unwrap_or_default())
                        })
                        .min_w(0.0)
                        .text_overflow(TextOverflow::Ellipsis),
                    )
                    .test_id(format!("sidebar-filter-{key}"))
                    .selected(move |r: &mut ReadCx<'_>| r.with(filter, |filter| *filter == current))
                    .on_press(move |w| {
                        w.set(filter, select.clone());
                        w.set(open, false);
                    })
                }))
        },
    )
}

fn active_filter(app: App, filter: Signal<ProjectFilter>) -> View {
    show(
        move |r| r.get(filter) != ProjectFilter::All,
        move |_| {
            row()
                .test_id("sidebar-filter-active")
                .align(AlignItems::Center)
                .gap(5.0)
                .px(7.0)
                .rounded(RadiusToken::Md)
                .bg(SELECTED)
                .child(metadata_icon(icons::FOLDER_OPEN))
                .child(
                    quiet_text(app, move |r: &mut ReadCx<'_>| r.get(filter).label(r, app))
                        .min_w(0.0)
                        .grow(1.0)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    icon_button(icons::X, "Clear project filter")
                        .test_id("sidebar-filter-clear")
                        .on_press(move |w| w.set(filter, ProjectFilter::All)),
                )
        },
    )
}

fn brand(b: &mut BuildCx<'_>, app: App) -> El {
    let chrome = chrome_padding(b);
    row()
        .test_id("sidebar-header")
        .window_drag_region(true)
        .shrink(0.0)
        .style_with(move |r, style| {
            let chrome = r.get(chrome);
            style.h(44.0_f32.max(chrome.bottom)).pl(8.0 + chrome.left)
        })
        .align(AlignItems::Center)
        .gap(7.0)
        .child(icon(brand_mark()).size(21.0).a11y_hidden())
        .child(
            text("Octoii")
                .test_id("sidebar-brand")
                .text_size(23.0)
                .text_weight(700)
                .grow(1.0),
        )
        .child(
            icon_button(icons::PANEL_LEFT, "Hide sidebar")
                .test_id("sidebar-collapse")
                .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                .on_press(move |w| w.set(app.sidebar_open, false)),
        )
}

fn brand_mark() -> Icon {
    // The original Octoii mark, in its 24 × 22 coordinate system.
    let path = Path::new()
        .move_to(point(0.0, 20.67))
        .cubic_bezier_to(point(2.67, 9.33), point(2.67, 18.67), point(2.67, 14.67))
        .cubic_bezier_to(point(12.0, 0.0), point(2.67, 4.18), point(6.85, 0.0))
        .cubic_bezier_to(point(21.33, 9.33), point(17.15, 0.0), point(21.33, 4.18))
        .cubic_bezier_to(point(24.0, 20.67), point(21.33, 14.67), point(21.33, 18.67))
        .cubic_bezier_to(point(16.67, 18.67), point(21.33, 22.67), point(18.0, 21.33))
        .cubic_bezier_to(point(12.0, 22.0), point(15.33, 21.33), point(13.33, 22.0))
        .cubic_bezier_to(point(7.33, 18.67), point(10.67, 22.0), point(8.67, 21.33))
        .cubic_bezier_to(point(0.0, 20.67), point(6.0, 21.33), point(2.67, 22.67))
        .close()
        .append(&Path::circle(point(9.0, 10.0), 1.67))
        .append(&Path::circle(point(15.0, 10.0), 1.67));
    Icon::new(
        "octoii",
        Rect::new(0.0, 0.0, 24.0, 22.0),
        [IconShape {
            path,
            style: PathStyle::Fill(FillRule::EvenOdd),
        }],
    )
}

fn navigation(app: App, pending: ReadSignal<usize>) -> El {
    col()
        .test_id("sidebar-actions")
        .gap(1.0)
        .shrink(0.0)
        .child(show(
            move |r| r.get(pending) > 0,
            move |_| {
                quiet_button(
                    app,
                    row()
                        .gap(8.0)
                        .child(
                            row()
                                .w(15.0)
                                .shrink(0.0)
                                .align(AlignItems::Center)
                                .justify(JustifyContent::Center)
                                .child(dot(app, ColorToken::Warning)),
                        )
                        .child(text("Needs you").grow(1.0))
                        .child(quiet_text(app, move |r: &mut ReadCx<'_>| {
                            r.get(pending).to_string()
                        })),
                )
                .test_id("sidebar-needs-you")
                .label("Needs you")
                .a11y_value(move |r: &mut ReadCx<'_>| r.get(pending).to_string())
                .selected(move |r: &mut ReadCx<'_>| r.get(app.section) == Section::Triage)
                .bg(move |r: &mut ReadCx<'_>| section_fill(r, app, Section::Triage))
                .on_press(move |w| app.navigate(w, Section::Triage))
            },
        ))
}

fn quick_navigation(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    popover(
        "sidebar-tools",
        open.into(),
        Placement::ABOVE.align(Align::End).fit(true),
        icon_button(icons::ELLIPSIS, "More sidebar tools")
            .size(24.0)
            .text_color(ColorToken::TextMuted),
        move |_| {
            col().min_w(150.0).children(
                [
                    (
                        icons::ALARM_CLOCK,
                        "Automations",
                        "sidebar-automations",
                        Section::Automations,
                    ),
                    (
                        icons::PLUG,
                        "Skills & MCP",
                        "sidebar-integrations",
                        Section::Integrations,
                    ),
                ]
                .map(|(glyph, title, id, section)| {
                    action(app, glyph, title)
                        .test_id(id)
                        .text_weight(400)
                        .on_press(move |w| {
                            w.set(open, false);
                            app.navigate(w, section);
                        })
                }),
            )
        },
    )
}

fn section_fill(r: &mut ReadCx<'_>, app: App, section: Section) -> Color {
    if r.get(app.section) == section {
        app.color(r, SELECTED)
    } else {
        Color::TRANSPARENT
    }
}

fn action(app: App, glyph: icons::LucideIcon, label: &'static str) -> El {
    quiet_button(
        app,
        row()
            .gap(8.0)
            .child(
                icon(glyph.into())
                    .size(15.0)
                    .shrink(0.0)
                    .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                    .a11y_hidden(),
            )
            .child(text(label).grow(1.0)),
    )
    .label(label)
}

pub(crate) fn quiet_button(app: App, element: El) -> El {
    button_part(element, KitSize::Sm, ButtonVariant::Ghost)
        .justify(JustifyContent::Start)
        .px(8.0)
        .min_h(29.0)
        .text_size(13.0)
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
}

pub(crate) fn quiet_text(app: App, content: impl IntoText) -> El {
    text(content)
        .text_size(11.0)
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
}

fn settled_shelf(
    app: App,
    threads: ReadList<String, Shelf>,
    open: Signal<bool>,
    now: Signal<u64>,
    children: ReadSignal<BTreeMap<String, usize>>,
) -> El {
    col()
        .test_id("sidebar-settled")
        .child(
            quiet_button(
                app,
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
                    .child(text("Settled").grow(1.0))
                    .child(quiet_text(app, move |r: &mut ReadCx<'_>| {
                        r.len(threads).to_string()
                    })),
            )
            .test_id("sidebar-settled-toggle")
            .controls("sidebar-settled-rows")
            .expanded(open)
            .text_color(ColorToken::TextMuted)
            .text_size(12.0)
            .on_press(move |w| w.update(open, |open| *open = !*open)),
        )
        .child(
            col()
                .id("sidebar-settled-rows")
                .gap(2.0)
                .child(each(threads, move |_, id, _| {
                    let id = id.clone();
                    let selected = id.clone();
                    col().child(show(
                        move |r| {
                            r.get(open)
                                || r.with(app.current, |active| active.as_ref() == Some(&selected))
                        },
                        move |b| thread_row(b, app, &id, now, children),
                    ))
                })),
        )
}

fn thread_row(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    now: Signal<u64>,
    children: ReadSignal<BTreeMap<String, usize>>,
) -> El {
    let summary = app.data.summaries.read_only().row(id.to_owned());
    let workspace = summary.clone();
    let project = b.memo(move |r| {
        let workspace = workspace.with(r, |thread| {
            thread.and_then(|thread| thread.workspace_id.clone())
        });
        r.with(app.data.catalog, |catalog| match workspace {
            Some(id) => catalog
                .workspaces
                .get(&id)
                .map_or(id, |project| project.name.clone()),
            None => "No project".into(),
        })
    });
    let pin = summary.clone();
    let lineage = summary.clone();
    let title = summary.clone();
    let label = summary.clone();
    let press = id.to_owned();
    let selected = id.to_owned();
    let count = id.to_owned();
    let model_id = id.to_owned();
    let status_id = id.to_owned();
    let catalog_status = summary.clone();
    let status = b.memo(move |r| {
        if catalog_status.with(r, |thread| thread.is_some_and(|thread| thread.archived)) {
            return ThreadStatus::Idle;
        }
        let live = r.with_row(app.data.threads, &status_id, |thread| {
            thread.map(|thread| {
                if thread.pending_approval.is_some() {
                    return ThreadStatus::WaitingApproval;
                }
                match thread.phase {
                    AgentPhase::Idle => ThreadStatus::Idle,
                    AgentPhase::RunningLlm | AgentPhase::RunningTools => ThreadStatus::Running,
                    AgentPhase::WaitingApproval => ThreadStatus::WaitingApproval,
                    AgentPhase::Dormant => ThreadStatus::Dormant,
                }
            })
        });
        live.unwrap_or_else(|| {
            catalog_status.with(r, |thread| {
                thread.map_or(ThreadStatus::Idle, |thread| thread.status)
            })
        })
    });
    let model = b.memo(move |r| {
        r.with_row(app.data.threads, &model_id, |thread| {
            thread
                .and_then(|thread| thread.meta.as_ref())
                .map(|meta| meta.model.as_str())
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
        })
    });

    let content = row()
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(6.0)
        .child(project_badge(app, project))
        .child(show(
            move |r| pin.with(r, |thread| thread.is_some_and(|thread| thread.pinned)),
            move |_| metadata_icon(icons::PIN),
        ))
        .child(
            quiet_text(app, move |r: &mut ReadCx<'_>| r.get(project))
                .min_w(0.0)
                .grow(1.0)
                .basis(0.0)
                .max_lines(1)
                .text_size(12.0)
                .text_overflow(TextOverflow::Ellipsis),
        )
        .child(child_count(b.memo(move |r| {
            r.with(children, |counts| counts.get(&count).copied().unwrap_or(0))
        })))
        .child(thread_changes(b, app, id, summary.clone(), status))
        .child(thread_status(summary.clone(), status, now));

    let trigger = button_part(
        col()
            .gap(3.0)
            .align(AlignItems::Stretch)
            .child(content)
            .child(
                row()
                    .align(AlignItems::Center)
                    .min_w(0.0)
                    .gap(5.0)
                    .child(show(
                        move |r| {
                            lineage.with(r, |thread| {
                                thread.is_some_and(|thread| thread.parent_thread_id.is_some())
                            })
                        },
                        move |_| metadata_icon(icons::CORNER_DOWN_RIGHT),
                    ))
                    .child(
                        text(move |r: &mut ReadCx<'_>| title.with(r, thread_title))
                            .grow(1.0)
                            .basis(0.0)
                            .min_w(0.0)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .child(show(
                        move |r| r.with(model, Option::is_some),
                        move |_| model_label(model),
                    )),
            ),
        KitSize::Sm,
        ButtonVariant::Ghost,
    )
    .test_id(format!("sidebar-thread-{id}"))
    .style_with(move |r, style| style.style(StyleProp::ColorMotion(app.control_motion(r))))
    .label(move |r: &mut ReadCx<'_>| {
        let phase = r.get(status);
        label.with(r, |thread| {
            let title = thread_title(thread);
            let state = match thread {
                Some(thread) if thread.archived => "Settled",
                Some(_) => match phase {
                    ThreadStatus::Idle => "Idle",
                    ThreadStatus::Running => "Working",
                    ThreadStatus::WaitingApproval => "Needs you",
                    ThreadStatus::Dormant => "Dormant",
                },
                None => return title,
            };
            format!("{title}, {state}")
        })
    })
    .selected(move |r: &mut ReadCx<'_>| selected_thread(r, app, &selected))
    .on_press(move |w| app.select(w, &press))
    .grow(1.0)
    .basis(0.0)
    .min_w(0.0)
    .align(AlignItems::Stretch)
    .justify(JustifyContent::Center)
    .min_h(48.0)
    .px(7.0)
    .py(5.0)
    .text_size(13.0)
    .text_weight(400)
    .text_color(ColorToken::TextMuted);
    thread_actions(b, app, id, summary, trigger)
}

pub(crate) fn project_badge(app: App, project: ReadSignal<String>) -> El {
    row()
        .size(16.0)
        .shrink(0.0)
        .rounded(4.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Success).multiply_alpha(0.16))
        .text_color(ColorToken::Success)
        .a11y_hidden()
        .child(
            text(move |r: &mut ReadCx<'_>| {
                r.with(project, |project| {
                    project
                        .chars()
                        .next()
                        .map(|mark| mark.to_lowercase().collect::<String>())
                        .unwrap_or_default()
                })
            })
            .text_size(10.0)
            .text_weight(600),
        )
}

fn metadata_icon(glyph: icons::LucideIcon) -> El {
    icon(glyph.into())
        .size(12.0)
        .shrink(0.0)
        .text_color(ColorToken::TextMuted)
        .a11y_hidden()
}

fn child_count(count: ReadSignal<usize>) -> View {
    show(
        move |r| r.get(count) > 0,
        move |_| {
            row()
                .gap(3.0)
                .align(AlignItems::Center)
                .shrink(0.0)
                .child(metadata_icon(icons::BOT))
                .child(text(move |r: &mut ReadCx<'_>| r.get(count).to_string()).text_size(11.0))
        },
    )
}

fn thread_changes(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    summary: RowSignal<String, ThreadSummary>,
    status: ReadSignal<ThreadStatus>,
) -> View {
    let id = id.to_owned();
    let counts = b.memo(move |r| {
        if !matches!(r.get(status), ThreadStatus::Idle | ThreadStatus::Dormant)
            || !summary.with(r, |thread| thread.is_some_and(|thread| !thread.archived))
        {
            return None;
        }
        r.with(app.workspace_info, |map| {
            let diff = map.get(&id)?;
            (!diff.files.is_empty()).then(|| change_counts(diff))
        })
    });
    show(
        move |r| r.with(counts, Option::is_some),
        move |_| {
            row()
                .gap(3.0)
                .shrink(0.0)
                .text_size(11.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        format!("+{}", r.get(counts).unwrap_or_default().1)
                    })
                    .text_color(DIFF_ADDED),
                )
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        format!("−{}", r.get(counts).unwrap_or_default().2)
                    })
                    .text_color(DIFF_REMOVED),
                )
        },
    )
}

fn thread_status(
    summary: RowSignal<String, ThreadSummary>,
    status: ReadSignal<ThreadStatus>,
    now: Signal<u64>,
) -> El {
    row()
        .align(AlignItems::Center)
        .shrink(0.0)
        .child(show(
            move |r| r.get(status) == ThreadStatus::WaitingApproval,
            move |_| {
                row()
                    .align(AlignItems::Center)
                    .gap(4.0)
                    .text_color(ColorToken::Warning)
                    .child(
                        icon(icons::SHIELD_QUESTION_MARK.into())
                            .size(12.0)
                            .a11y_hidden(),
                    )
                    .child(text("Waiting for you").text_size(11.0))
            },
        ))
        .child(
            text(move |r: &mut ReadCx<'_>| {
                let now = r.get(now);
                let status = r.get(status);
                summary.with(r, |thread| {
                    thread.map_or_else(String::new, |thread| {
                        let updated = thread.updated_hlc.physical_ms;
                        match (thread.archived, status) {
                            (false, ThreadStatus::WaitingApproval) => String::new(),
                            (false, ThreadStatus::Running) => working_time(now, updated),
                            _ => relative_time(now, updated),
                        }
                    })
                })
            })
            .text_size(11.0)
            .text_color(move |r: &mut ReadCx<'_>| {
                if r.get(status) == ThreadStatus::Running {
                    ColorToken::Accent
                } else {
                    ColorToken::TextMuted
                }
            }),
        )
}

fn model_label(model: ReadSignal<Option<String>>) -> El {
    row()
        .align(AlignItems::Center)
        .w(16.0)
        .shrink(0.0)
        .tooltip(move |r: &mut ReadCx<'_>| r.get(model).unwrap_or_default())
        .child(metadata_icon(icons::CPU))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Settlement {
    Settle,
    Restore,
    InProgress,
}

impl Settlement {
    fn from_summary(summary: Option<&ThreadSummary>) -> Self {
        match summary {
            Some(thread) if thread.archived => Self::Restore,
            Some(thread) if matches!(thread.status, ThreadStatus::Idle | ThreadStatus::Dormant) => {
                Self::Settle
            }
            _ => Self::InProgress,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Settle | Self::InProgress => "Settle thread",
            Self::Restore => "Restore thread",
        }
    }

    fn action_id(self, id: &str) -> String {
        match self {
            Self::Settle | Self::InProgress => format!("sidebar-settle-{id}"),
            Self::Restore => format!("sidebar-restore-{id}"),
        }
    }

    fn apply(self, w: &mut WriteCx<'_>, app: App, id: &str) {
        match self {
            Self::Settle => app.set_archived(w, id, true),
            Self::Restore => app.set_archived(w, id, false),
            Self::InProgress => {}
        }
    }
}

fn thread_actions(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    summary: RowSignal<String, ThreadSummary>,
    trigger: El,
) -> El {
    const ITEM: &str = "settlement";
    let settlement = b.memo(move |r| summary.with(r, Settlement::from_summary));
    let open = b.signal(false);
    let choices = b.derive_list(move |r| {
        let action = r.get(settlement);
        vec![(
            ITEM,
            Choice::new(action.label()).disabled(action == Settlement::InProgress),
        )]
    });
    let menu = MenuState::new(b, Binding::from(open), choices);
    let context = ContextMenuState::new(b, menu);
    let id = id.to_owned();
    let selected_id = id.clone();
    let panel_id = format!("sidebar-thread-menu-{id}");
    let actions_id = format!("sidebar-thread-actions-{id}");
    let trigger = context.trigger(
        trigger,
        Placement::BELOW.align(Align::End).fit(true),
        move |_| {
            let action_id = id.clone();
            menu.items(
                col()
                    .test_id(panel_id.clone())
                    .min_w(144.0)
                    .p(4.0)
                    .rounded(RadiusToken::Md)
                    .border(1.0)
                    .border_color(ColorToken::Border)
                    .bg(POPOVER)
                    .shadow(ShadowToken::Lg)
                    .child(
                        menu.item(
                            quiet_button(
                                app,
                                text(move |r: &mut ReadCx<'_>| r.get(settlement).label()),
                            )
                            .test_id({
                                let id = id.clone();
                                move |r: &mut ReadCx<'_>| r.get(settlement).action_id(&id)
                            })
                            .on_press(move |w| w.get(settlement).apply(w, app, &action_id)),
                            &ITEM,
                        ),
                    ),
            )
        },
    );
    row()
        .group("sidebar-thread")
        .w(rel(1.0))
        .rounded(RadiusToken::Md)
        .bg(move |r: &mut ReadCx<'_>| {
            if selected_thread(r, app, &selected_id) {
                app.color(r, SELECTED)
            } else {
                Color::TRANSPARENT
            }
        })
        .align(AlignItems::Center)
        .min_w(0.0)
        .child(trigger)
        .child(show(
            move |r| r.get(settlement) != Settlement::InProgress,
            move |_| {
                icon_button(icons::ELLIPSIS, "Thread actions")
                    .test_id(actions_id.clone())
                    .preserve_focus_on_press()
                    .display(Display::None)
                    .when(When::GroupHover("sidebar-thread"), |p| {
                        p.display(Display::Flex)
                    })
                    .when(When::Touch, |p| p.display(Display::Flex))
                    .on_press(move |w| menu.set_open(w, true))
            },
        ))
}

fn selected_thread(r: &mut ReadCx<'_>, app: App, id: &str) -> bool {
    r.get(app.section) == Section::Thread
        && r.with(app.current, |current| current.as_deref() == Some(id))
}

pub(crate) fn thread_title(thread: Option<&ThreadSummary>) -> String {
    thread
        .map(|thread| thread.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or("Untitled thread")
        .to_owned()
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

fn relative_time(now: u64, updated: u64) -> String {
    if updated == 0 {
        return String::new();
    }
    let minutes = now.saturating_sub(updated) / 60_000;
    match minutes {
        0 => "now".into(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    }
}

fn working_time(now: u64, began: u64) -> String {
    if began == 0 {
        return String::new();
    }
    let seconds = now.saturating_sub(began) / 1000;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        relative_time(now, began)
    }
}

fn dot(app: App, token: ColorToken) -> El {
    el().size(6.0)
        .shrink(0.0)
        .rounded(3.0)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, token))
        .a11y_hidden()
}

fn peers(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    let state = PopoverState::controlled(open.into())
        .focus_trap(FocusTrapFeatures::INITIAL_FOCUS | FocusTrapFeatures::RESTORE_FOCUS);
    let trigger = state.button(
        quiet_button(
            app,
            row()
                .min_w(0.0)
                .gap(6.0)
                .child(el().size(6.0).shrink(0.0).rounded(3.0).a11y_hidden().bg(
                    move |r: &mut ReadCx<'_>| {
                        let token = if r.with(app.data.daemon, Option::is_some) {
                            ColorToken::Success
                        } else {
                            ColorToken::TextMuted
                        };
                        app.color(r, token)
                    },
                ))
                .child(
                    quiet_text(app, move |r: &mut ReadCx<'_>| {
                        let daemon = if r.with(app.data.daemon, Option::is_some) {
                            "Daemon"
                        } else {
                            "Runtime"
                        };
                        let peers = r.with(app.data.catalog, |catalog| catalog.peer_paths.len());
                        let noun = if peers == 1 { "peer" } else { "peers" };
                        format!("{daemon} · {peers} {noun}")
                    })
                    .text_overflow(TextOverflow::Ellipsis),
                ),
        )
        .min_w(0.0)
        .grow(1.0)
        .test_id("sidebar-peers")
        .label("Daemon and peers"),
    );
    state.overlay(
        trigger,
        Placement::ABOVE.align(Align::Start).fit(true),
        move |b| state.panel(peer_panel(b, app)),
    )
}

fn peer_panel(b: &mut BuildCx<'_>, app: App) -> El {
    let peers = b.derive_list(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| {
            let mut entries = catalog
                .devices
                .iter()
                .filter(|(_, device)| device.id != local)
                .map(|(key, device)| {
                    (
                        key.clone(),
                        (device.name.clone(), catalog.peer_paths.get(key).copied()),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>();
            for (key, path) in &catalog.peer_paths {
                entries.entry(key.clone()).or_insert_with(|| {
                    (
                        format!("Peer {}", key.chars().take(8).collect::<String>()),
                        Some(*path),
                    )
                });
            }
            entries.into_iter().collect()
        })
    });
    col()
        .test_id("sidebar-peers-popover")
        .w(255.0)
        .max_h(300.0)
        .overflow_y(Overflow::Scroll)
        .gap(8.0)
        .p(12.0)
        .rounded(12.0)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border))
        .bg(move |r: &mut ReadCx<'_>| app.color(r, POPOVER))
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
        .shadow(ShadowToken::Lg)
        .child(
            text("Daemon & peers")
                .role(Role::Heading)
                .text_size(13.0)
                .text_weight(600),
        )
        .child(
            quiet_text(app, move |r: &mut ReadCx<'_>| {
                r.with(app.data.daemon, |daemon| {
                    daemon.as_ref().map_or_else(
                        || "Resident daemon status unavailable".into(),
                        |status| format!("Local socket connected · PID {}", status.pid),
                    )
                })
            })
            .test_id("sidebar-daemon-status"),
        )
        .child(show(
            move |r| r.len(peers) == 0,
            move |_| quiet_text(app, "No other devices enrolled"),
        ))
        .child(each(peers, move |_, key, entry| {
            let name = entry.clone();
            row()
                .test_id(format!("sidebar-peer-{key}"))
                .gap(8.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        name.with(r, |peer| peer.map(|p| p.0.clone()).unwrap_or_default())
                    })
                    .text_size(12.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(quiet_text(app, move |r: &mut ReadCx<'_>| {
                    entry.with(r, |peer| {
                        peer.and_then(|peer| peer.1.as_ref())
                            .map_or_else(|| "No active path".into(), path_label)
                    })
                }))
        }))
        .child(show(
            move |r| r.with(app.last_sync, Option::is_some),
            move |_| {
                quiet_text(app, move |r: &mut ReadCx<'_>| {
                    r.get(app.last_sync).unwrap_or_default()
                })
            },
        ))
        .child(
            action(app, icons::REFRESH_CW, "Sync now")
                .test_id("sidebar-sync")
                .on_press(move |w| app.sync(w)),
        )
}

fn path_label(path: &PeerPath) -> String {
    let via = format!("{:?}", path.via);
    let via = if via == "Ice" { "ICE" } else { via.as_str() };
    format!("{via} {} ms", path.rtt_ms)
}
