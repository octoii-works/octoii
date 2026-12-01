use std::{collections::BTreeMap, fmt};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, button, icon_button, popover};
use octoii_core::catalog::WorkspaceColor;

use crate::{
    App,
    design::{
        controls::nav_row,
        keyed_by,
        tokens::SPACE_3,
        workbench::{HAIRLINE, telemetry, workspace_color},
    },
};

use super::{SidebarState, list::projection::Activity};

const STRIP_HEIGHT: f32 = 24.0;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum ProjectFilter {
    All,
    Personal,
    Workspace(String),
}

impl fmt::Display for ProjectFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::Personal => f.write_str("personal"),
            Self::Workspace(id) => write!(f, "workspace-{id}"),
        }
    }
}

impl ProjectFilter {
    pub fn matches(&self, workspace: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::Personal => workspace.is_none(),
            Self::Workspace(id) => workspace == Some(id),
        }
    }

    fn test_id(&self) -> String {
        format!("sidebar-filter-{self}")
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Project {
    pub name: String,
    pub emoji: Option<String>,
    pub color: Option<WorkspaceColor>,
}

pub(super) type Projects = BTreeMap<String, Project>;

pub(super) fn projects(b: &mut BuildCx<'_>, app: App) -> ReadSignal<Projects> {
    b.memo(move |r| {
        r.with(app.data.catalog, |catalog| {
            catalog
                .workspaces
                .iter()
                .map(|(id, workspace)| {
                    (
                        id.clone(),
                        Project {
                            name: workspace.name.clone(),
                            emoji: workspace.marker.emoji().map(str::to_owned),
                            color: workspace.marker.color,
                        },
                    )
                })
                .collect()
        })
    })
}

pub(super) fn strip(
    b: &mut BuildCx<'_>,
    state: SidebarState,
    projects: ReadSignal<Projects>,
    activity: ReadSignal<Activity>,
) -> View {
    b.watch(
        move |r| {
            let ProjectFilter::Workspace(id) = r.get(state.filter) else {
                return true;
            };
            r.with(projects, |projects| projects.contains_key(&id))
        },
        move |w, valid, _| {
            if !valid {
                w.set(state.filter, ProjectFilter::All);
            }
        },
    );
    let any_projects = move |r: &mut ReadCx<'_>| r.with(projects, |projects| !projects.is_empty());
    let has_activity = move |r: &mut ReadCx<'_>| {
        let current = r.get(activity);
        current.waiting > 0 || current.running || r.get(state.active)
    };

    show(
        move |r| any_projects(r) || has_activity(r),
        move |_| {
            row()
                .test_id("sidebar-filters")
                .h(STRIP_HEIGHT)
                .shrink(0.0)
                .min_w(0.0)
                .pl(SPACE_3)
                .pr(SPACE_3)
                .gap(2.0)
                .align(AlignItems::Center)
                .child(show(any_projects, move |b| {
                    project_picker(b, state, projects)
                }))
                .child(el().grow(1.0).basis(0.0).a11y_hidden())
                .child(show(has_activity, move |_| {
                    button(move |r: &mut ReadCx<'_>| {
                        let waiting = r.get(activity).waiting;
                        if waiting > 0 {
                            format!("Waiting {waiting}")
                        } else {
                            "Active".into()
                        }
                    })
                    .sm()
                    .ghost()
                    .style_label(|style| style.text_size(11.0))
                    .build()
                    .test_id("sidebar-active-filter")
                    .h(STRIP_HEIGHT)
                    .min_h(0.0)
                    .px(5.0)
                    .shrink(0.0)
                    .selected(state.active)
                    .when(State::SELECTED, |style| {
                        style.bg(ColorToken::Text.alpha(0.045))
                    })
                    .on_press(move |w| w.update(state.active, |active| *active = !*active))
                }))
        },
    )
}

fn project_picker(b: &mut BuildCx<'_>, state: SidebarState, projects: ReadSignal<Projects>) -> El {
    let open = b.signal(false);
    let choices = b.derive_list(move |r| {
        let mut items = r.with(projects, |projects| {
            projects
                .iter()
                .map(|(id, project)| (ProjectFilter::Workspace(id.clone()), project.clone()))
                .collect::<Vec<_>>()
        });
        items.sort_by(|(_, left), (_, right)| left.name.cmp(&right.name));
        items.insert(
            0,
            (
                ProjectFilter::Personal,
                Project {
                    name: "Personal".into(),
                    ..Default::default()
                },
            ),
        );
        items.insert(
            0,
            (
                ProjectFilter::All,
                Project {
                    name: "All".into(),
                    ..Default::default()
                },
            ),
        );
        items
    });
    let picker = popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("sidebar-project-filter")
        .popup(
            PopupOptions::default()
                .placement(Placement::BELOW.align(Align::Start).fit(true))
                .width(196.0)
                .max_height(260.0),
        )
        .style_panel(|style| {
            style
                .bg(ColorToken::SurfaceElevated)
                .border(1.0)
                .border_color(HAIRLINE)
                .rounded(8.0)
                .p(4.0)
        })
        .trigger(
            button("")
                .sm()
                .ghost()
                .build()
                .h(STRIP_HEIGHT)
                .min_h(0.0)
                .px(0.0)
                .min_w(0.0)
                .border(0.0)
                .bg(Color::TRANSPARENT)
                .text_color(ColorToken::TextMuted)
                .hover(|style| style.bg(Color::TRANSPARENT).text_color(ColorToken::Text))
                .label(move |r: &mut ReadCx<'_>| {
                    format!(
                        "Filter threads: {}",
                        selected_project(r, state, projects).name
                    )
                })
                .child(project_caption(
                    move |r| selected_project(r, state, projects),
                    false,
                )),
        )
        .content(move |_| {
            col().min_h(0.0).overflow_y(Overflow::Scroll).child(each(
                choices,
                move |_, key, entry| {
                    let select = key.clone();
                    let selected = key.clone();
                    nav_row(project_caption(
                        move |r| r.try_get(entry).unwrap_or_default(),
                        false,
                    ))
                    .test_id(key.test_id())
                    .selected(move |r: &mut ReadCx<'_>| {
                        r.with(state.filter, |value| *value == selected)
                    })
                    .on_press(move |w| {
                        w.set(state.filter, select.clone());
                        w.set(open, false);
                    })
                },
            ))
        })
        .build(b);
    row().align(AlignItems::Center).min_w(0.0).gap(2.0).child((
        picker,
        show(
            move |r| r.get(state.filter) != ProjectFilter::All,
            move |_| {
                icon_button(icons::X)
                    .label("Clear project filter")
                    .build()
                    .size(STRIP_HEIGHT)
                    .min_h(0.0)
                    .shrink(0.0)
                    .test_id("sidebar-project-clear")
                    .on_press(move |w| w.set(state.filter, ProjectFilter::All))
            },
        ),
    ))
}

fn selected_project(
    r: &mut ReadCx<'_>,
    state: SidebarState,
    projects: ReadSignal<Projects>,
) -> Project {
    let name = match r.get(state.filter) {
        ProjectFilter::All => "All",
        ProjectFilter::Personal => "Personal",
        ProjectFilter::Workspace(id) => {
            return r.with(projects, |projects| {
                projects.get(&id).cloned().unwrap_or_default()
            });
        }
    };
    Project {
        name: name.into(),
        ..Default::default()
    }
}

pub(super) fn project_caption(
    project: impl Fn(&mut ReadCx<'_>) -> Project + Copy + 'static,
    mono: bool,
) -> El {
    let name = move |r: &mut ReadCx<'_>| project(r).name;
    let name = if mono { telemetry(name) } else { text(name) };
    row()
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(3.0)
        .child(keyed_by(
            "sidebar-workspace-marker",
            move |r| {
                let entry = project(r);
                (entry.emoji, entry.color)
            },
            |_, (emoji, color)| {
                let mut badge = row()
                    .align(AlignItems::Center)
                    .gap(2.0)
                    .shrink(0.0)
                    .a11y_hidden();
                if let Some(emoji) = emoji {
                    let glyph = marker_icon(emoji);
                    let color = color.map(workspace_color);
                    badge =
                        badge.child(icon(glyph.into()).size(11.0).style_with(move |_, style| {
                            match color {
                                Some(tint) => style.text_color(tint),
                                None => style.text_color(ColorToken::TextMuted),
                            }
                        }));
                } else if let Some(color) = color {
                    badge = badge.child(el().size(6.0).rounded(3.0).bg(workspace_color(*color)));
                }
                badge
            },
        ))
        .child(
            name.text_size(11.0)
                .min_w(0.0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis),
        )
}

fn marker_icon(emoji: &str) -> icons::LucideIcon {
    match emoji {
        "🧪" => icons::FLASK_CONICAL,
        "🦊" | "🐙" => icons::BOT,
        "🚀" => icons::ROCKET,
        "📦" | "📁" => icons::FOLDER_CODE,
        "⚙️" | "🔧" => icons::WRENCH,
        "🔒" => icons::LOCK,
        "🌿" => icons::GIT_BRANCH,
        _ => icons::FOLDER,
    }
}
