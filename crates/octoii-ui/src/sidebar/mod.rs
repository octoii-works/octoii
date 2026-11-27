mod footer;
mod list;

use std::{collections::BTreeMap, fmt, sync::Arc};

use octara::model::paint::IconShape;
use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, icon_button, popover, search_field};
use octoii_core::catalog::ThreadSummary;
use octoii_runtime::reactive::CatalogProjection;

use crate::{
    App, Section,
    bridge::thread_title_text,
    design::{
        controls::{nav_row, quiet_text},
        tokens::{HEADER_HEIGHT, SPACE_2},
    },
    shell::chrome_padding,
    theme::{SELECTED, SIDEBAR},
};

pub(crate) fn sidebar(b: &mut BuildCx<'_>, app: App) -> El {
    let query = b.signal(String::new());
    let filter = b.signal(ProjectFilter::All);
    let projects = project_names(b, app.data.catalog);
    let threads = list::threads(b, app, query, filter, projects);
    let pending = b.memo(move |r| app.data.approvals(r).len());

    col()
        .test_id("sidebar")
        .role(Role::Navigation)
        .label("Threads and navigation")
        .h(rel(1.0))
        .min_h(0.0)
        .min_w(0.0)
        .px(SPACE_2)
        .bg(move |r: &mut ReadCx<'_>| {
            let tint = app.color(r, SIDEBAR);
            let system = r.get(app.appearance.system);
            let opaque = r.with(app.appearance.theme, |theme| {
                theme.active(system).palette.opaque_windows
            });
            if matches!(app.appearance.window_material, WindowMaterial::Vibrancy(_))
                && !r.get(app.layout.compact)
                && !opaque
            {
                tint.multiply_alpha(0.84)
            } else {
                tint
            }
        })
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
        .child(brand(b, app))
        .child(toolbar(b, app, query, filter, projects))
        .child(active_filter(app, filter, projects))
        .child(navigation(app, pending))
        .child(threads)
        .child(footer::footer(b, app))
}

#[derive(Clone, Eq, PartialEq, Hash)]
enum ProjectFilter {
    All,
    Workspace(String),
    Unassigned,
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
    fn label(&self, r: &mut ReadCx<'_>, projects: ReadSignal<ProjectNames>) -> String {
        match self {
            Self::All => "All projects".into(),
            Self::Workspace(id) => r.with(projects, |projects| {
                projects
                    .get(id)
                    .map_or_else(|| id.clone(), |project| project.label.clone())
            }),
            Self::Unassigned => "No project".into(),
        }
    }

    fn includes(&self, workspace: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::Workspace(id) => workspace == Some(id),
            Self::Unassigned => workspace.is_none(),
        }
    }
}

#[derive(PartialEq)]
struct ProjectName {
    id: String,
    label: String,
}

type ProjectNames = BTreeMap<String, ProjectName>;

fn project_names(
    b: &mut BuildCx<'_>,
    catalog: Signal<Arc<CatalogProjection>>,
) -> ReadSignal<ProjectNames> {
    b.memo(move |r| {
        r.with(catalog, |catalog| {
            catalog
                .workspaces
                .iter()
                .map(|(key, workspace)| {
                    (
                        key.clone(),
                        ProjectName {
                            id: workspace.id.clone(),
                            label: workspace.name.clone(),
                        },
                    )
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
    projects: ReadSignal<ProjectNames>,
) -> El {
    row()
        .test_id("sidebar-toolbar")
        .align(AlignItems::Center)
        .shrink(0.0)
        .gap(4.0)
        .pl(8.0)
        .pb(3.0)
        .child(
            search_field(
                b,
                "sidebar-search",
                "Search threads",
                query.into(),
                |editor| {
                    editor
                        .px(1.0)
                        .py(4.0)
                        .bg(Color::TRANSPARENT)
                        .border_color(Color::TRANSPARENT)
                        .text_size(13.0)
                },
            )
            .min_w(0.0)
            .grow(1.0)
            .gap(5.0),
        )
        .child(project_filter(b, app, filter, projects))
        .child(
            icon_button(icons::SQUARE_PEN, "New thread")
                .test_id("sidebar-new-thread")
                .tooltip("New thread  ⌘N")
                .on_press(|w| w.request_command("octoii.new")),
        )
}

fn project_filter(
    b: &mut BuildCx<'_>,
    app: App,
    filter: Signal<ProjectFilter>,
    projects: ReadSignal<ProjectNames>,
) -> El {
    let open = b.signal(false);
    let unassigned = app
        .data
        .summaries
        .read_only()
        .filter(b, |thread| thread.workspace_id.is_none());
    let has_unassigned = b.memo(move |r| r.len(unassigned) > 0);
    let options = b.derive_list(move |r| {
        let mut options = r.with(projects, |projects| {
            projects
                .values()
                .map(|project| {
                    (
                        ProjectFilter::Workspace(project.id.clone()),
                        project.label.clone(),
                    )
                })
                .collect::<Vec<_>>()
        });
        options.sort_by(|(_, left), (_, right)| left.cmp(right));
        options.insert(0, (ProjectFilter::All, "All projects".into()));
        if r.get(has_unassigned) {
            options.push((ProjectFilter::Unassigned, "No project".into()));
        }
        options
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
        b,
        "sidebar-filter",
        open.into(),
        PopupOptions::default().placement(Placement::BELOW.align(Align::End).fit(true)),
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
                    nav_row(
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

fn active_filter(
    app: App,
    filter: Signal<ProjectFilter>,
    projects: ReadSignal<ProjectNames>,
) -> View {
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
                    quiet_text(app, move |r: &mut ReadCx<'_>| {
                        r.get(filter).label(r, projects)
                    })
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
            style
                .h(HEADER_HEIGHT.max(chrome.bottom))
                .pl(SPACE_2 + chrome.left)
        })
        .align(AlignItems::Center)
        .gap(SPACE_2)
        .child(icon(brand_mark()).size(18.0).a11y_hidden())
        .child(
            text("Octoii")
                .test_id("sidebar-brand")
                .text_size(15.0)
                .text_weight(600)
                .grow(1.0),
        )
        .child(
            icon_button(icons::PANEL_LEFT, "Hide sidebar")
                .test_id("sidebar-collapse")
                .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                .on_press(move |w| w.set(app.layout.sidebar_open, false)),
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
                nav_row(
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
                .selected(move |r: &mut ReadCx<'_>| r.get(app.layout.section) == Section::Triage)
                .bg(move |r: &mut ReadCx<'_>| section_fill(r, app, Section::Triage))
                .on_press(move |w| app.navigate(w, Section::Triage))
            },
        ))
}

fn section_fill(r: &mut ReadCx<'_>, app: App, section: Section) -> Color {
    if r.get(app.layout.section) == section {
        app.color(r, SELECTED)
    } else {
        Color::TRANSPARENT
    }
}

fn thread_title(thread: Option<&ThreadSummary>) -> String {
    thread_title_text(thread).to_owned()
}

pub(crate) fn project_mark(app: App, name: &str) -> El {
    let initial = name
        .chars()
        .next()
        .map(|mark| mark.to_lowercase().collect::<String>())
        .unwrap_or_default();
    project_badge_box(app, text(initial).text_size(10.0).text_weight(600))
}

fn project_badge(app: App, project: ReadSignal<String>) -> El {
    project_badge_box(
        app,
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

fn project_badge_box(app: App, content: El) -> El {
    row()
        .size(16.0)
        .shrink(0.0)
        .rounded(4.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Success).multiply_alpha(0.14))
        .text_color(ColorToken::Success)
        .a11y_hidden()
        .child(content)
}

fn metadata_icon(glyph: icons::LucideIcon) -> El {
    icon(glyph.into())
        .size(12.0)
        .shrink(0.0)
        .text_color(ColorToken::TextMuted)
        .a11y_hidden()
}

fn dot(app: App, token: ColorToken) -> El {
    el().size(6.0)
        .shrink(0.0)
        .rounded(3.0)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, token))
        .a11y_hidden()
}
