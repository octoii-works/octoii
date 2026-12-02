use std::collections::BTreeMap;

use octara::prelude::*;
use octara_icons as icons;
use octoii_core::catalog::WorkspaceColor;

use crate::{
    App,
    design::{keyed_by, stream::mono_meta, workbench::workspace_color},
};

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

pub(super) fn project_caption(
    project: impl Fn(&mut ReadCx<'_>) -> Project + Copy + 'static,
    mono: bool,
) -> El {
    let name = move |r: &mut ReadCx<'_>| project(r).name;
    let name = if mono { mono_meta(name) } else { text(name) };
    row()
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(sp(1.5))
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
                    badge = badge.child(text(emoji.clone()).text_size(11.0));
                } else if let Some(color) = color {
                    badge = badge.child(
                        icon(icons::FOLDER.into())
                            .size(11.0)
                            .text_color(workspace_color(*color)),
                    );
                } else {
                    badge = badge.child(
                        icon(icons::FOLDER.into())
                            .size(11.0)
                            .text_color(ColorToken::TextMuted),
                    );
                }
                badge
            },
        ))
        .child(
            name.text_xs()
                .min_w(0.0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis),
        )
}
