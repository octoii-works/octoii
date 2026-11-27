//! Shared right-panel and inline views.

mod artifact;
mod browser;
mod diff;
mod files;
mod surface;
mod terminal;

use std::{collections::BTreeMap, fmt, future::Future, sync::Arc};

use octara::{
    prelude::*,
    runtime::task::{AsyncMemo, AsyncState},
};
use octara_kit::{ButtonVariant as Variant, Size as ControlSize, button};
use octara_markdown::{BlockSlot, BlockSlotRenderer, MarkdownConfig, markdown_with};
use octoii_core::view::{
    DurableView, ViewAnchor, ViewEvidence, ViewKind, ViewPayload, ViewRef, ViewTarget,
};
use octoii_runtime::{RuntimeHandle, workspace::WorkspaceDiff};

use crate::{
    App,
    design::{controls::list_row, surface::toolbar_bar},
    panel::TabKey,
};

pub(super) fn render(b: &mut BuildCx<'_>, app: App, thread: &str, key: &TabKey) -> El {
    match key {
        TabKey::Changes => diff::changes(b, app, thread, diff::DiffSource::Workspace),
        TabKey::Files => files::files(b, app, thread),
        TabKey::Terminals => terminal::terminal_index(b, app, thread),
        TabKey::Browser => browser::browser_tab(b, app, thread),
        TabKey::Surfaces => surface::surface_index(b, app, thread),
        TabKey::Artifacts => artifact::artifact_index(b, app, thread),
        TabKey::View(id) => durable(app, thread, id),
        TabKey::Terminal(id) => terminal::terminal(
            b,
            ViewOwner::new(app, thread, key.clone(), format!("terminal:{id}")),
            id,
        ),
        TabKey::Artifact(id) => {
            let owner = ViewOwner::new(app, thread, key.clone(), format!("artifact:{id}"));
            artifact::artifact(owner, id, None)
        }
        TabKey::Target(index) => match b.read(|r| app.layout.panel.target(r, thread, *index)) {
            Some(target) => {
                let (id, _) = target_context(&target);
                target_view(b, ViewOwner::new(app, thread, key.clone(), id), target)
            }
            None => status("View unavailable"),
        },
    }
}

fn durable(app: App, thread: &str, id: &str) -> El {
    let owner = ViewOwner::new(app, thread, TabKey::View(id.into()), id.into());
    col()
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .child(durable_content(
            app,
            thread,
            id,
            move |b, view| match &view.content {
                ViewPayload::Surface(content) => surface::surface(b, owner.clone(), content),
                ViewPayload::Target(target) => target_view(b, owner.clone(), target.clone()),
            },
        ))
}

pub(crate) fn inline_view(_b: &mut BuildCx<'_>, app: App, thread: &str, id: &str) -> El {
    let content_thread = Arc::<str>::from(thread);
    col()
        .min_w(0)
        .test_id("inline-view")
        .child(durable_content(
            app,
            thread,
            id,
            move |b, view| match &view.content {
                ViewPayload::Surface(content) => surface::surface_inline(b, app, content),
                ViewPayload::Target(ViewTarget::Browser { page }) => {
                    browser::browser_inline(page, Some(&view.title))
                }
                ViewPayload::Target(target) => inline_target(b, app, &content_thread, target),
            },
        ))
}

pub(crate) fn inline_target(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    target: &ViewTarget,
) -> El {
    match target {
        ViewTarget::File {
            path,
            start_line,
            end_line,
        } => files::file_inline(b, app, thread, path, line_anchor(*start_line, *end_line)),
        ViewTarget::Diff { old, new, path } => {
            diff::target_inline(b, app, thread, old.clone(), new.clone(), path.clone())
        }
        ViewTarget::Terminal { terminal } => terminal::terminal_inline(b, terminal),
        ViewTarget::Artifact { artifact_id, path } => {
            artifact::artifact_inline(app, thread, artifact_id, path.clone())
        }
        ViewTarget::Browser { page } => browser::browser_inline(page, None),
    }
}

pub(crate) fn inline_changes(
    b: &mut BuildCx<'_>,
    app: App,
    _thread: &str,
    diff: Arc<WorkspaceDiff>,
) -> El {
    diff::changes_inline(b, app, diff, None)
}

fn durable_content(
    app: App,
    thread: &str,
    id: &str,
    mut render: impl FnMut(&mut BuildCx<'_>, &DurableView) -> El + 'static,
) -> View {
    let projection = app.data.threads.read_only().row(thread.to_owned());
    let view_id = id.to_owned();
    keyed(
        move |r| {
            DurableSelection(projection.with(r, |thread| {
                thread.and_then(|thread| thread.views.get(&view_id).cloned())
            }))
        },
        move |b, selection| {
            let Some(view) = &selection.0 else {
                return status("View unavailable");
            };
            render(b, view)
        },
    )
}

struct DurableSelection(Option<Arc<DurableView>>);

impl PartialEq for DurableSelection {
    fn eq(&self, other: &Self) -> bool {
        same_shared(&self.0, &other.0)
    }
}

impl fmt::Display for DurableSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(view) => write!(f, "{}:{}", view.id, view.revision),
            None => f.write_str("unavailable"),
        }
    }
}

#[derive(Clone)]
pub(super) struct ViewOwner {
    pub app: App,
    pub thread: Arc<str>,
    pub key: TabKey,
    pub id: String,
}

impl ViewOwner {
    pub(super) fn new(app: App, thread: &str, key: TabKey, id: String) -> Self {
        Self {
            app,
            thread: thread.into(),
            key,
            id,
        }
    }

    pub(super) fn select(&self, w: &mut WriteCx<'_>, anchor: ViewAnchor) {
        self.app
            .layout
            .panel
            .set_anchor(w, &self.thread, self.key.clone(), anchor);
    }

    pub(super) fn stage(
        &self,
        w: &mut WriteCx<'_>,
        kind: ViewKind,
        anchor: ViewAnchor,
        evidence: ViewEvidence,
        note: Option<String>,
    ) {
        self.app.stage_ref(
            w,
            &self.thread,
            ViewRef {
                view_id: self.id.clone(),
                kind,
                anchor,
                evidence,
                note,
            },
        );
        if w.get(self.app.layout.compact) {
            w.set(self.app.layout.panel_open, false);
        }
    }

    pub(super) fn stage_text(
        &self,
        w: &mut WriteCx<'_>,
        kind: ViewKind,
        anchor: ViewAnchor,
        text: &str,
        note: Option<String>,
    ) {
        self.stage(
            w,
            kind,
            anchor,
            ViewEvidence::Text {
                snippet: text.into(),
            },
            note,
        );
    }
}

fn target_view(b: &mut BuildCx<'_>, owner: ViewOwner, target: ViewTarget) -> El {
    match target {
        ViewTarget::File {
            path,
            start_line,
            end_line,
        } => files::file(b, owner, path, line_anchor(start_line, end_line)),
        ViewTarget::Diff { old, new, path } => {
            let app = owner.app;
            let thread = owner.thread.clone();
            diff::changes(
                b,
                app,
                &thread,
                diff::DiffSource::View(Arc::new(diff::DiffTarget {
                    owner,
                    old,
                    new,
                    path,
                })),
            )
        }
        ViewTarget::Terminal { terminal: id } => terminal::terminal(b, owner, &id),
        ViewTarget::Artifact { artifact_id, path } => artifact::artifact(owner, &artifact_id, path),
        ViewTarget::Browser { page } => browser::browser(b, owner, &page),
    }
}

pub(crate) fn status(message: impl IntoText) -> El {
    text(message)
        .role(Role::Status)
        .text_color(ColorToken::TextMuted)
        .text_size(FontSizeToken::Sm)
        .p(12)
}

pub(super) fn viewport() -> El {
    col()
        .grow(1.0)
        .basis(0)
        .min_w(0)
        .min_h(0)
        .overflow_y(Overflow::Scroll)
}

pub(super) fn toolbar() -> El {
    toolbar_bar()
}

pub(super) fn quiet(label: impl IntoText) -> El {
    text(label)
        .text_size(FontSizeToken::Xs)
        .text_color(ColorToken::TextMuted)
}

pub(super) fn code(label: impl IntoText) -> El {
    text(label)
        .text_family(FontFamilyToken::Mono)
        .text_size(FontSizeToken::Xs)
        .text_wrap(TextWrap::None)
}

pub(super) fn source_code(label: impl IntoText, app: App) -> El {
    code(label).style_with(move |r, style| {
        let size = r.with(app.appearance.theme, |theme| theme.code_font_size);
        style.text_size(f32::from(size))
    })
}

fn preview_viewport() -> El {
    col()
        .min_w(0)
        .min_h(0)
        .max_h(360)
        .overflow_y(Overflow::Scroll)
}

fn preview_markdown(b: &mut BuildCx<'_>, app: App, content: &str) -> El {
    b.provide::<Arc<dyn BlockSlotRenderer>>(Arc::new(PreviewSlots));
    markdown_with(
        b,
        content,
        MarkdownConfig::chat()
            .theme_with(move |r| r.with(app.appearance.prose_theme, |prose| prose.theme))
            .on_link(|_, _| true),
    )
    .min_w(0)
}

struct PreviewSlots;

impl BlockSlotRenderer for PreviewSlots {
    fn render_slot(&self, _b: &mut BuildCx<'_>, _slot: &BlockSlot) -> Option<El> {
        None
    }
}

pub(super) fn selectable_row(content: El) -> El {
    list_row(content)
}

pub(super) fn committed_generation(r: &mut ReadCx<'_>, app: App, thread: &str) -> Option<u64> {
    app.data
        .thread(r, thread)
        .and_then(|thread| thread.committed_generation)
}

pub(super) fn query<K, T, E, F, Fut>(
    b: &mut BuildCx<'_>,
    app: App,
    key: impl Fn(&mut ReadCx<'_>) -> K + 'static,
    fetch: F,
) -> AsyncMemo<Arc<T>>
where
    K: Clone + PartialEq + 'static,
    T: 'static,
    E: fmt::Display + 'static,
    F: Fn(RuntimeHandle, K) -> Fut + 'static,
    Fut: Future<Output = Result<T, E>> + 'static,
{
    b.async_memo(key, move |requested, task| {
        let future = task
            .write(|w| app.runtime(w))
            .map(|runtime| fetch(runtime, requested));
        async move {
            let future = future.ok_or_else(|| "The view was closed.".to_owned())?;
            future
                .await
                .map(Arc::new)
                .map_err(|error| error.to_string())
        }
    })
}

enum Load<T> {
    Pending,
    Ready(Arc<T>),
    Failed(String),
}

impl<T> PartialEq for Load<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Pending, Self::Pending) => true,
            (Self::Ready(a), Self::Ready(b)) => Arc::ptr_eq(a, b),
            (Self::Failed(a), Self::Failed(b)) => a == b,
            _ => false,
        }
    }
}

impl<T> fmt::Display for Load<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pending => "loading",
            Self::Ready(_) => "ready",
            Self::Failed(_) => "failed",
        })
    }
}

pub(super) fn loaded<T: 'static>(
    query: AsyncMemo<Arc<T>>,
    label: &'static str,
    mut render: impl FnMut(&mut BuildCx<'_>, &Arc<T>) -> El + 'static,
) -> View {
    keyed(
        move |r| {
            r.with(query.read_only(), |state| match state {
                AsyncState::Pending { .. } => Load::Pending,
                AsyncState::Ready(value) => Load::Ready(value.clone()),
                AsyncState::Failed { error, .. } => Load::Failed(error.clone()),
            })
        },
        move |b, state| match state {
            Load::Pending => status(label),
            Load::Ready(value) => render(b, value),
            Load::Failed(error) => col().child(status(error.clone())).child(
                button("Retry", ControlSize::Sm, Variant::Secondary)
                    .test_id("panel-view-retry")
                    .align_self(AlignItems::Start)
                    .on_press(move |w| query.refresh(w)),
            ),
        },
    )
}

fn same_shared<T: PartialEq>(first: &Option<Arc<T>>, second: &Option<Arc<T>>) -> bool {
    match (first, second) {
        (Some(first), Some(second)) => Arc::ptr_eq(first, second) || first == second,
        (None, None) => true,
        _ => false,
    }
}

struct IndexSource<T>(Option<Arc<BTreeMap<String, Arc<T>>>>);

impl<T> PartialEq for IndexSource<T> {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(first), Some(second)) => Arc::ptr_eq(first, second),
            (None, None) => true,
            _ => false,
        }
    }
}

fn durable_index<T: 'static>(
    b: &mut BuildCx<'_>,
    source: impl Fn(&mut ReadCx<'_>) -> IndexSource<T> + 'static,
    label: impl Fn(&T) -> Option<(&str, &str)> + 'static,
) -> ReadList<String, String> {
    let rows = b.list_from([]);
    b.watch(source, move |w, source, _| {
        let entries = source
            .0
            .iter()
            .flat_map(|map| map.values())
            .filter_map(|value| label(value))
            .map(|(key, label)| (key.to_owned(), label.to_owned()))
            .collect();
        w.reconcile_list(rows, entries);
    });
    rows.read_only()
}

pub(super) fn index_view(
    rows: ReadList<String, String>,
    id: &'static str,
    empty: &'static str,
    thread: Arc<str>,
    select: impl Fn(&mut WriteCx<'_>, &str, &str) + Clone + 'static,
) -> El {
    viewport()
        .test_id(id)
        .child(show(move |r| r.len(rows) == 0, move |_| status(empty)))
        .child(each(rows, move |_, key, label| {
            let key = key.clone();
            let thread = thread.clone();
            let select = select.clone();
            button(
                bind(move |r| label.read(r).unwrap_or_default()),
                ControlSize::Md,
                Variant::Ghost,
            )
            .justify(JustifyContent::Start)
            .test_id(format!("{id}-{key}"))
            .on_press(move |w| select(w, &thread, &key))
        }))
}

fn line_anchor(start: Option<u64>, end: Option<u64>) -> ViewAnchor {
    match start {
        Some(start) if start > 0 => ViewAnchor::Lines {
            start,
            end: end.unwrap_or(start).max(start),
        },
        _ => ViewAnchor::Whole,
    }
}

pub(crate) fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub(crate) fn file_id(path: &str) -> String {
    format!("file:{path}")
}

pub(crate) fn diff_id(path: Option<&str>) -> String {
    path.map_or_else(|| "changes".into(), |path| format!("diff:{path}"))
}

pub(crate) fn target_context(target: &ViewTarget) -> (String, ViewAnchor) {
    match target {
        ViewTarget::File {
            path,
            start_line,
            end_line,
        } => (file_id(path), line_anchor(*start_line, *end_line)),
        ViewTarget::Diff { path, .. } => (diff_id(path.as_deref()), ViewAnchor::Whole),
        ViewTarget::Artifact { artifact_id, path } => (
            format!("artifact:{artifact_id}"),
            path.as_ref()
                .map_or(ViewAnchor::Whole, |path| ViewAnchor::Item {
                    id: path.clone(),
                }),
        ),
        ViewTarget::Browser { page } => (format!("browser:{page}"), ViewAnchor::Whole),
        ViewTarget::Terminal { terminal } => (format!("terminal:{terminal}"), ViewAnchor::Whole),
    }
}

pub(crate) fn target_label(target: &ViewTarget) -> String {
    match target {
        ViewTarget::File { path, .. } => basename(path).into(),
        ViewTarget::Diff { path, .. } => path.as_deref().map_or("Changes", basename).into(),
        ViewTarget::Artifact { artifact_id, path } => path
            .as_deref()
            .map_or(artifact_id.as_str(), basename)
            .into(),
        ViewTarget::Browser { page } => page.clone(),
        ViewTarget::Terminal { terminal } => terminal.clone(),
    }
}

pub(super) fn prefix(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

pub(super) fn excerpt<'a>(lines: impl IntoIterator<Item = &'a str>, limit: usize) -> String {
    let mut text = String::new();
    for line in lines {
        if text.len() == limit {
            break;
        }
        let remaining = limit - text.len();
        text.push_str(prefix(line, remaining));
        if line.len() >= remaining {
            break;
        }
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durable_index_visits_rows_only_when_the_shared_map_changes() {
        use octara::runtime::graph::{delta::Changes, list::ListDelta};
        use octara_inspect::driver::HeadlessDriver;
        use std::{cell::Cell, rc::Rc};

        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let entries: Arc<BTreeMap<String, Arc<(String, String)>>> = Arc::new(
            (0..512)
                .map(|index| {
                    let id = format!("id-{index:03}");
                    (id.clone(), Arc::new((id, format!("Item {index}"))))
                })
                .collect(),
        );
        let visits = Rc::new(Cell::new(0));
        let observed = visits.clone();
        let initial = entries.clone();
        let (source, rows) = app
            .build(move |b| {
                let source = b.signal(initial);
                let rows = durable_index(
                    b,
                    move |r| IndexSource(Some(r.get(source))),
                    move |entry| {
                        observed.set(observed.get() + 1);
                        Some((&entry.0, &entry.1))
                    },
                );
                (source, rows)
            })
            .unwrap();
        let mut cursor = app.update(|w| w.read(|r| r.list_cursor(rows))).unwrap();
        assert_eq!(visits.get(), 512);

        for _ in 0..50 {
            app.update(|w| w.set(source, entries.clone())).unwrap();
        }
        assert_eq!(visits.get(), 512);
        let changes = app
            .update(|w| w.read(|r| r.list_changes(rows, &mut cursor)))
            .unwrap();
        assert_eq!(changes, Changes::Delta(vec![]));

        let mut updated = entries;
        let key = "id-111".to_owned();
        Arc::make_mut(&mut updated).insert(key.clone(), Arc::new((key.clone(), "Updated".into())));
        app.update(|w| w.set(source, updated)).unwrap();
        let changes = app
            .update(|w| w.read(|r| r.list_changes(rows, &mut cursor)))
            .unwrap();
        assert_eq!(changes, Changes::Delta(vec![ListDelta::Update(key)]));
    }

    #[test]
    fn frozen_evidence_respects_unicode_boundaries() {
        assert_eq!(excerpt(["héllo", "world"], 2), "h");
        assert_eq!(excerpt(["héllo", "world"], 7), "héllo\n");
    }
}
