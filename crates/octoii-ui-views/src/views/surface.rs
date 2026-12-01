//! Structured Surface view (Detail, Table, Metrics, Checklist).

use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    data_table,
    headless::{
        DataTableState,
        data::data_table::{Column, SortMode},
    },
};
use octoii_core::view::{
    ChecklistStatus, SurfaceContent, TableColumn, TableRow, ViewKind, ViewTarget,
};
use octoii_ui_core::App;

use super::{
    IndexSource, ViewOwner, durable_index, index_view, preview_markdown, preview_viewport, quiet,
    selectable_row, viewport,
};
use crate::panel::{self, PanelState};

pub(super) fn surface_index(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let panel = PanelState::from_context(b);
    let thread = Arc::<str>::from(thread);
    let source = b.row_signal(app.data.threads, thread.to_string());
    let rows = durable_index(
        b,
        move |r| IndexSource(r.try_with(source, |thread| thread.views.clone())),
        |view| (view.kind() == ViewKind::Surface && view.open).then_some((&view.id, &view.title)),
    );
    index_view(
        rows,
        "panel-surfaces",
        "No surfaces in this thread",
        thread,
        move |w, thread, id| {
            panel::open_view(w, &app, panel, thread, id);
        },
    )
}

pub(super) fn surface(b: &mut BuildCx<'_>, owner: ViewOwner, content: &SurfaceContent) -> El {
    let app = owner.app;
    let panel = owner.panel;
    let link_thread = owner.thread;
    surface_content(
        b,
        viewport().p(12).gap(8),
        "panel-surface",
        content,
        |b, content| octara_markdown::markdown(b, content),
        move |id, visual, target| surface_link(app, panel, &link_thread, id, visual, target),
    )
}

pub(super) fn surface_inline(b: &mut BuildCx<'_>, app: App, content: &SurfaceContent) -> El {
    surface_content(
        b,
        preview_viewport().p(8).gap(6),
        "inline-surface",
        content,
        |b, content| preview_markdown(b, app, content),
        |id, visual, _| visual.test_id(id),
    )
}

fn surface_content(
    b: &mut BuildCx<'_>,
    body: El,
    id: &'static str,
    content: &SurfaceContent,
    markdown: impl FnOnce(&mut BuildCx<'_>, &str) -> El,
    link: impl Fn(String, El, Option<&ViewTarget>) -> El + Clone + 'static,
) -> El {
    match content {
        SurfaceContent::Detail {
            summary,
            markdown: content,
            metadata,
        } => body
            .test_id(format!("{id}-detail"))
            .children(
                summary
                    .as_ref()
                    .map(|summary| text(summary.clone()).text_weight(600)),
            )
            .child(markdown(b, content))
            .children(metadata.iter().map(|item| {
                link(
                    format!("{id}-item-{}", item.id),
                    pair(&item.label, &item.value),
                    item.target.as_ref(),
                )
            })),
        SurfaceContent::Table {
            columns,
            rows,
            caption,
        } => body
            .test_id(format!("{id}-table"))
            .overflow_x(Overflow::Scroll)
            .children(caption.as_ref().map(|caption| quiet(caption.clone())))
            .child(surface_table(b, id, columns, rows, link)),
        SurfaceContent::Metrics { items } => {
            body.test_id(format!("{id}-metrics"))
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
                    link(
                        format!("{id}-item-{}", item.id),
                        visual,
                        item.target.as_ref(),
                    )
                }))
        }
        SurfaceContent::Checklist { items } => body
            .test_id(format!("{id}-checklist"))
            .role(Role::List)
            .children(items.iter().map(|item| {
                let (glyph, state, color) = match item.status {
                    ChecklistStatus::Pass => (icons::CHECK, "Passed", ColorToken::Success),
                    ChecklistStatus::Fail => (icons::X, "Failed", ColorToken::Danger),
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
                    .child(quiet(state).text_family(FontFamilyToken::Mono));
                link(
                    format!("{id}-item-{}", item.id),
                    visual,
                    item.target.as_ref(),
                )
            })),
    }
}

fn surface_table(
    b: &mut BuildCx<'_>,
    id: &'static str,
    columns: &[TableColumn],
    rows: &[TableRow],
    link: impl Fn(String, El, Option<&ViewTarget>) -> El + Clone + 'static,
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
    data_table(state, rows)
        .border(0)
        .rounded(0)
        .style_header(|style| style.bg(Color::TRANSPARENT))
        .sort_by(|column, first, second| first.cells.get(*column).cmp(&second.cells.get(*column)))
        .cell(move |b, column, index, row| {
            let Some(entry) = b.read(|r| r.try_get(row)) else {
                return el();
            };
            link(
                format!("{id}-cell-{index}-{column}"),
                text(entry.cells.get(*column).cloned().unwrap_or_default())
                    .text_size(FontSizeToken::Sm),
                entry.target.as_ref().or(targets[*column].target.as_ref()),
            )
            .min_h(26.0)
        })
        .min_w((count * 100) as f32)
        .build(b)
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
                .text_family(FontFamilyToken::Mono)
                .tabular_nums(true)
                .text_size(FontSizeToken::Sm)
                .text_color(ColorToken::TextMuted),
        )
}

fn surface_link(
    app: App,
    panel: PanelState,
    thread: &Arc<str>,
    id: String,
    visual: El,
    target: Option<&ViewTarget>,
) -> El {
    match target {
        Some(target) => {
            let target = target.clone();
            let thread = thread.clone();
            selectable_row(visual)
                .test_id(id)
                .on_press(move |w| panel::open_target(w, app, panel, &thread, target.clone()))
        }
        None => visual.test_id(id),
    }
}
