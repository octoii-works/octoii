//! Structured Surface view (Detail, Table, Metrics, Checklist).

use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    data_table,
    headless::{
        DataTableState,
        data_table::{Column, SortMode},
    },
};
use octoii_core::view::{
    ChecklistStatus, SurfaceContent, TableColumn, TableRow, ViewKind, ViewTarget,
};

use super::{IndexSource, ViewOwner, durable_index, index_view, quiet, selectable_row, viewport};
use crate::{
    App, panel,
    theme::{DIFF_ADDED, DIFF_REMOVED},
};

pub(super) fn surface_index(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = Arc::<str>::from(thread);
    let source = app.data.threads.read_only().row(thread.to_string());
    let rows = durable_index(
        b,
        move |r| IndexSource(source.with(r, |thread| thread.map(|thread| thread.views.clone()))),
        |view| (view.kind() == ViewKind::Surface && view.open).then_some((&view.id, &view.title)),
    );
    index_view(
        rows,
        "panel-surfaces",
        "No surfaces in this thread",
        thread,
        move |w, thread, id| {
            panel::open_view(w, &app, thread, id);
        },
    )
}

pub(super) fn surface(b: &mut BuildCx<'_>, owner: ViewOwner, content: &SurfaceContent) -> El {
    let body = viewport().test_id("panel-surface").p(12).gap(8);
    match content {
        SurfaceContent::Detail {
            summary,
            markdown: content,
            metadata,
        } => body
            .test_id("panel-surface-detail")
            .children(
                summary
                    .as_ref()
                    .map(|summary| text(summary.clone()).text_weight(600)),
            )
            .child(crate::prose::render(b, owner.app, &owner.thread, content))
            .children(metadata.iter().map(|item| {
                surface_link(
                    &owner,
                    format!("panel-surface-item-{}", item.id),
                    pair(&item.label, &item.value),
                    item.target.as_ref(),
                )
            })),
        SurfaceContent::Table {
            columns,
            rows,
            caption,
        } => body
            .test_id("panel-surface-table")
            .overflow_x(Overflow::Scroll)
            .children(caption.as_ref().map(|caption| quiet(caption.clone())))
            .child(surface_table(b, owner.clone(), columns, rows)),
        SurfaceContent::Metrics { items } => {
            body.test_id("panel-surface-metrics")
                .children(items.iter().map(|item| {
                    let value = format!(
                        "{}{}",
                        item.value,
                        item.unit
                            .as_deref()
                            .map(|unit| format!(" {unit}"))
                            .unwrap_or_default()
                    );
                    let visual = col()
                        .w(rel(1.0))
                        .gap(4)
                        .child(pair(&item.label, &value))
                        .children(item.detail.as_ref().map(|detail| quiet(detail.clone())));
                    surface_link(
                        &owner,
                        format!("panel-surface-item-{}", item.id),
                        visual,
                        item.target.as_ref(),
                    )
                }))
        }
        SurfaceContent::Checklist { items } => body
            .test_id("panel-surface-checklist")
            .role(Role::List)
            .children(items.iter().map(|item| {
                let (glyph, state, color) = match item.status {
                    ChecklistStatus::Pass => (icons::CHECK, "Passed", DIFF_ADDED),
                    ChecklistStatus::Fail => (icons::X, "Failed", DIFF_REMOVED),
                    ChecklistStatus::Skipped => {
                        (icons::CIRCLE_MINUS, "Skipped", ColorToken::TextMuted)
                    }
                    ChecklistStatus::Pending => (icons::CLOCK, "Pending", ColorToken::TextMuted),
                };
                let visual = row()
                    .w(rel(1.0))
                    .gap(8)
                    .align(AlignItems::Center)
                    .child(icon(glyph.into()).size(14).text_color(color).a11y_hidden())
                    .child(
                        col()
                            .grow(1.)
                            .min_w(0)
                            .gap(2)
                            .child(text(item.label.clone()).text_size(FontSizeToken::Sm))
                            .children(item.scope.as_ref().map(|scope| quiet(scope.clone())))
                            .children(item.detail.as_ref().map(|detail| quiet(detail.clone()))),
                    )
                    .child(quiet(state));
                surface_link(
                    &owner,
                    format!("panel-surface-item-{}", item.id),
                    visual,
                    item.target.as_ref(),
                )
            })),
    }
}

fn surface_table(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    columns: &[TableColumn],
    rows: &[TableRow],
) -> El {
    let sort = b.signal(Vec::new());
    let state = DataTableState::<usize, usize>::new(
        b,
        columns
            .iter()
            .enumerate()
            .map(|(index, column)| (index, Column::new(&column.label).sortable())),
        SortMode::Single,
        sort,
        None,
    );
    let rows = b.list_from(rows.iter().cloned().enumerate()).read_only();
    let count = columns.len();
    let targets = Arc::<[TableColumn]>::from(columns);
    data_table(
        b,
        state,
        rows,
        None,
        |column, first, second| first.cells.get(*column).cmp(&second.cells.get(*column)),
        move |b, column, index, row| {
            let Some(entry) = b.read(|r| row.read(r)) else {
                return el();
            };
            surface_link(
                &owner,
                format!("panel-surface-cell-{index}-{column}"),
                text(entry.cells.get(*column).cloned().unwrap_or_default())
                    .text_size(FontSizeToken::Sm),
                entry.target.as_ref().or(targets[*column].target.as_ref()),
            )
            .min_h(26.0)
        },
    )
    .min_w((count * 100) as f32)
}

fn pair(label: &str, value: &str) -> El {
    row()
        .align(AlignItems::Center)
        .gap(8)
        .w(rel(1.0))
        .child(
            text(label.to_owned())
                .text_size(FontSizeToken::Sm)
                .min_w(0)
                .grow(1.),
        )
        .child(
            text(value.to_owned())
                .text_size(FontSizeToken::Sm)
                .text_color(ColorToken::TextMuted),
        )
}

fn surface_link(owner: &ViewOwner, id: String, visual: El, target: Option<&ViewTarget>) -> El {
    match target {
        Some(target) => {
            let target = target.clone();
            let owner = owner.clone();
            selectable_row(visual)
                .test_id(id)
                .on_press(move |w| panel::open_target(w, owner.app, &owner.thread, target.clone()))
        }
        None => visual.test_id(id),
    }
}
