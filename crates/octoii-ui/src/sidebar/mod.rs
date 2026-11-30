mod footer;
mod list;

use std::{collections::BTreeMap, fmt, sync::Arc};

use octara::model::paint::IconShape;
use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, icon_button, popover, search_field};
use octoii_client::reactive::CatalogProjection;
use octoii_core::catalog::ThreadSummary;

use crate::{
    App,
    bridge::thread_title_text,
    design::{
        controls::{nav_row, quiet_text},
        tokens::{HEADER_HEIGHT, SPACE_2},
    },
    theme::SIDEBAR,
};

static CHROME: CompiledStyle = CompiledStyle::new(
    [
        CompiledStyle::fingerprint("octoii sidebar geometry"),
        CompiledStyle::fingerprint("octoii sidebar material"),
        0,
    ],
    &[
        StyleProp::PaddingLeft(sp(2.0)),
        StyleProp::PaddingRight(sp(2.0)),
    ],
    &[StyleProp::Material(MaterialToken::GlassChrome)],
    &[],
    &[],
);

#[ui]
pub(crate) fn sidebar(b: &mut BuildCx<'_>, app: App) -> El {
    let query = b.signal(String::new());
    let filter = b.signal(ProjectFilter::All);
    let projects = project_names(b, app.data.catalog);
    let threads = list::threads(b, app, query, filter, projects);
    let pending = b.memo(move |r| app.waiting_approval_count(r));

    col()
        .compiled_style(&CHROME)
        .test_id("sidebar")
        .role(Role::Navigation)
        .label("Threads and navigation")
        .h(rel(1.0))
        .min_h(0.0)
        .min_w(0.0)
        .style_with(move |r, style| {
            if matches!(r.get(app.appearance.material), WindowMaterial::Opaque) {
                style.material(MaterialToken::Solid).bg(SIDEBAR)
            } else {
                style.glass_chrome()
            }
        })
        .text_color(ColorToken::Text)
        .child((
            brand(app),
            waiting_chip(app, pending),
            toolbar(b, app, query, filter, projects),
            active_filter(filter, projects),
            threads,
            footer::footer(b, app),
        ))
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
            search_field(query.into())
                .input_id("sidebar-search")
                .label("Search threads")
                .configure_editor(|editor| {
                    editor
                        .px(1.0)
                        .py(4.0)
                        .bg(Color::TRANSPARENT)
                        .border_color(Color::TRANSPARENT)
                        .text_size(13.0)
                })
                .build(b)
                .min_w(0.0)
                .grow(1.0)
                .gap(5.0),
        )
        .child(project_filter(b, app, filter, projects))
        .child(
            icon_button(icons::SQUARE_PEN)
                .label("New thread")
                .build()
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
    let trigger = icon_button(icons::LIST_FILTER)
        .label("Filter by project")
        .build()
        .selected(move |r: &mut ReadCx<'_>| r.get(filter) != ProjectFilter::All)
        .bg(move |r: &mut ReadCx<'_>| -> ColorValue {
            if r.get(filter) == ProjectFilter::All {
                Color::TRANSPARENT.into()
            } else {
                ColorToken::SurfaceSelected.into()
            }
        });
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("sidebar-filter")
        .popup(PopupOptions::default().placement(Placement::BELOW.align(Align::End).fit(true)))
        .trigger(trigger)
        .content(move |_| {
            col()
                .min_w(168.0)
                .max_w(224.0)
                .max_h(280.0)
                .overflow_y(Overflow::Scroll)
                .child(each(options, move |_, key, name| {
                    let select = key.clone();
                    let current = key.clone();
                    nav_row(
                        text(move |r: &mut ReadCx<'_>| r.try_get(name).unwrap_or_default())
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
        })
        .build(b)
}

fn active_filter(filter: Signal<ProjectFilter>, projects: ReadSignal<ProjectNames>) -> View {
    show(
        move |r| r.get(filter) != ProjectFilter::All,
        move |_| {
            row()
                .test_id("sidebar-filter-active")
                .align(AlignItems::Center)
                .gap(5.0)
                .px(7.0)
                .rounded(RadiusToken::Md)
                .bg(ColorToken::SurfaceSelected)
                .child(metadata_icon(icons::FOLDER_OPEN))
                .child(
                    quiet_text(move |r: &mut ReadCx<'_>| r.get(filter).label(r, projects))
                        .min_w(0.0)
                        .grow(1.0)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    icon_button(icons::X)
                        .label("Clear project filter")
                        .build()
                        .test_id("sidebar-filter-clear")
                        .on_press(move |w| w.set(filter, ProjectFilter::All)),
                )
        },
    )
}

fn brand(app: App) -> El {
    row()
        .test_id("sidebar-header")
        .window_drag_region(true)
        .shrink(0.0)
        .style_with(move |r, style| {
            let chrome = r.get(app.layout.chrome_padding);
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
            icon_button(icons::PANEL_LEFT)
                .label("Hide sidebar")
                .build()
                .test_id("sidebar-collapse")
                .text_color(ColorToken::TextMuted)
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

fn waiting_chip(app: App, pending: ReadSignal<usize>) -> View {
    show(
        move |r| r.get(pending) > 0,
        move |_| {
            nav_row(
                row()
                    .align(AlignItems::Center)
                    .gap(SPACE_2)
                    .child(dot(ColorToken::Warning))
                    .child(text(move |r: &mut ReadCx<'_>| {
                        format!("{} waiting", r.get(pending))
                    }))
                    .child(icon(icons::ARROW_RIGHT.into()).size(13.0).a11y_hidden()),
            )
            .test_id("sidebar-needs-you")
            .label("Next waiting approval")
            .a11y_value(move |r: &mut ReadCx<'_>| r.get(pending).to_string())
            .align_self(AlignItems::Start)
            .mb(4.0)
            .shrink(0.0)
            .text_color(ColorToken::Warning)
            .on_press(move |w| app.next_approval(w))
        },
    )
}

fn thread_title(thread: Option<&ThreadSummary>) -> String {
    thread_title_text(thread).to_owned()
}

pub(crate) fn project_mark(name: &str) -> El {
    let initial = name
        .chars()
        .next()
        .map(|mark| mark.to_lowercase().collect::<String>())
        .unwrap_or_default();
    project_badge_box(text(initial).text_size(10.0).text_weight(600))
}

fn project_badge(project: ReadSignal<String>) -> El {
    project_badge_box(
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

fn project_badge_box(content: El) -> El {
    row()
        .size(16.0)
        .shrink(0.0)
        .rounded(4.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .bg(ColorToken::Success.alpha(0.14))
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

fn dot(token: ColorToken) -> El {
    el().size(6.0)
        .shrink(0.0)
        .rounded(3.0)
        .bg(token)
        .a11y_hidden()
}
