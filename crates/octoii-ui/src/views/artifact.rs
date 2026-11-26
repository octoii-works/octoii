//! Artifact manifest browser and previewer.

use std::{fmt, sync::Arc};

use octara::prelude::*;
use octara_kit::{ButtonVariant as Variant, Size as ControlSize, button, separator};
use octoii_core::view::{ArtifactManifest, ViewAnchor, ViewEvidence, ViewKind};

use super::{
    IndexSource, ViewOwner, code, durable_index, index_view, loaded, prefix, query, quiet,
    same_shared, selectable_row, status, toolbar, viewport,
};
use crate::{
    App,
    panel::{self, TabKey},
    theme::SELECTED,
};

pub(super) fn artifact_index(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = Arc::<str>::from(thread);
    let source = app.data.threads.read_only().row(thread.to_string());
    let rows = durable_index(
        b,
        move |r| {
            IndexSource(source.with(r, |thread| thread.map(|thread| thread.artifacts.clone())))
        },
        |artifact| Some((&artifact.id, &artifact.title)),
    );
    index_view(
        rows,
        "panel-artifacts",
        "No artifacts in this thread",
        thread,
        move |w, thread, id| {
            panel::open_tab(w, app, thread, TabKey::Artifact(id.into()));
        },
    )
}

pub(super) fn artifact(owner: ViewOwner, artifact: &str, selected: Option<String>) -> El {
    let app = owner.app;
    let artifact = Arc::<str>::from(artifact);
    let source = app.data.threads.read_only().row(owner.thread.to_string());
    col()
        .test_id("panel-artifact")
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .child(keyed(
            move |r| {
                ManifestSelection(source.with(r, |thread| {
                    thread.and_then(|thread| thread.artifacts.get(artifact.as_ref()).cloned())
                }))
            },
            move |b, manifest| {
                let Some(manifest) = &manifest.0 else {
                    return status("Artifact unavailable");
                };
                artifact_files(b, owner.clone(), manifest.clone(), selected.clone())
            },
        ))
}

struct ManifestSelection(Option<Arc<ArtifactManifest>>);

impl PartialEq for ManifestSelection {
    fn eq(&self, other: &Self) -> bool {
        same_shared(&self.0, &other.0)
    }
}

impl fmt::Display for ManifestSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_ref().map_or("missing", |manifest| &manifest.id))
    }
}

fn artifact_files(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    manifest: Arc<ArtifactManifest>,
    initial: Option<String>,
) -> El {
    let remembered = b.read(|r| owner.app.layout.panel.anchor(r, &owner.thread, &owner.key));
    let initial = match remembered {
        Some(ViewAnchor::Item { id }) if manifest.files.contains_key(&id) => Some(id),
        _ => initial,
    };
    let selected = b.signal(initial.or_else(|| {
        let mut paths = manifest.files.keys();
        paths.next().filter(|_| paths.next().is_none()).cloned()
    }));
    let chosen = manifest.clone();
    col()
        .grow(1.)
        .basis(0)
        .min_w(0)
        .min_h(0)
        .child(
            toolbar().child(
                text(manifest.title.clone())
                    .min_w(0)
                    .text_overflow(TextOverflow::Ellipsis),
            ),
        )
        .child(separator())
        .child(
            col()
                .max_h(144)
                .overflow_y(Overflow::Scroll)
                .children(manifest.files.iter().map(|(path, entry)| {
                    let path = path.clone();
                    let read_path = path.clone();
                    let owner = owner.clone();
                    selectable_row(
                        row()
                            .w(rel(1.0))
                            .gap(6)
                            .child(
                                text(path.clone())
                                    .grow(1.)
                                    .min_w(0)
                                    .text_overflow(TextOverflow::Ellipsis),
                            )
                            .child(quiet(format!("{} B", entry.size))),
                    )
                    .test_id(format!("panel-artifact-file-{path}"))
                    .style_with(move |r, style| {
                        if r.with(selected, |current| current.as_ref() == Some(&read_path)) {
                            style.bg(SELECTED)
                        } else {
                            style
                        }
                    })
                    .on_press(move |w| {
                        w.set(selected, Some(path.clone()));
                        owner.select(w, ViewAnchor::Item { id: path.clone() });
                    })
                })),
        )
        .child(separator())
        .child(keyed(
            move |r| r.get(selected).unwrap_or_default(),
            move |b, path| {
                let Some(entry) = chosen.files.get(path) else {
                    return status("Select an artifact file.");
                };
                let id = chosen.id.clone();
                let fetch_path = path.clone();
                let fetch_thread = owner.thread.clone();
                let bytes = query(
                    b,
                    owner.app,
                    |_| (),
                    move |runtime, ()| {
                        let id = id.clone();
                        let path = fetch_path.clone();
                        let thread = fetch_thread.clone();
                        async move { runtime.artifact_file(&thread, &id, &path).await }
                    },
                );
                let media_type = entry.media_type.clone();
                let size = entry.size;
                let path = path.clone();
                let owner = owner.clone();
                let blob = entry.blob.clone();
                col().grow(1.).basis(0).min_h(0).min_w(0).child(loaded(
                    bytes,
                    "Loading artifact…",
                    move |b, bytes| {
                        let owner = owner.clone();
                        let content = std::str::from_utf8(bytes)
                            .ok()
                            .filter(|content| !content.contains('\0'));
                        let preview = match content {
                            Some(value) if media_type == "text/markdown" => {
                                crate::prose::render(b, owner.app, &owner.thread, value)
                            }
                            Some(value) => code(value).text_wrap(TextWrap::Words).selectable(true),
                            None => status(format!("{media_type} · {size} B")),
                        };
                        let evidence = match content {
                            Some(text) => ViewEvidence::Text {
                                snippet: format!("{path}\n{}", prefix(text, 12 * 1024)),
                            },
                            None if media_type.starts_with("image/") => ViewEvidence::Snapshot {
                                blob: blob.clone(),
                                media_type: media_type.clone(),
                            },
                            None => ViewEvidence::Text {
                                snippet: format!("{path} · {media_type} · {size} bytes"),
                            },
                        };
                        let reference = path.clone();
                        col()
                            .grow(1.)
                            .min_w(0)
                            .min_h(0)
                            .child(
                                toolbar()
                                    .child(
                                        quiet(media_type.clone())
                                            .min_w(0)
                                            .text_overflow(TextOverflow::Ellipsis),
                                    )
                                    .child(spacer())
                                    .child(
                                        button("Add reference", ControlSize::Sm, Variant::Ghost)
                                            .test_id("panel-artifact-reference")
                                            .on_press(move |w| {
                                                owner.stage(
                                                    w,
                                                    ViewKind::Artifact,
                                                    ViewAnchor::Item {
                                                        id: reference.clone(),
                                                    },
                                                    evidence.clone(),
                                                    None,
                                                );
                                            }),
                                    ),
                            )
                            .child(
                                viewport()
                                    .test_id("panel-artifact-preview")
                                    .p(12)
                                    .child(preview),
                            )
                    },
                ))
            },
        ))
}
