//! Artifact manifest browser and previewer.

use std::{fmt, sync::Arc};

use octara::prelude::*;
use octara_kit::{button, separator};
use octoii_core::view::{ArtifactEntry, ArtifactManifest, ViewAnchor, ViewEvidence, ViewKind};
use octoii_ui_core::{
    App,
    design::code::{SOURCE_PREVIEW_BYTES, paint_source, source_language},
};

use super::{
    IndexSource, ViewOwner, code, durable_index, index_view, loaded, prefix, preview_markdown,
    preview_viewport, query, quiet, same_shared, selectable_row, status, toolbar, viewport,
};
use crate::panel::{self, PanelState, TabKey};

pub(super) fn artifact_index(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let panel = PanelState::from_context(b);
    let thread = Arc::<str>::from(thread);
    let source = b.row_signal(app.data.threads, thread.to_string());
    let rows = durable_index(
        b,
        move |r| IndexSource(r.try_with(source, |thread| thread.artifacts.clone())),
        |artifact| Some((&artifact.id, &artifact.title)),
    );
    index_view(
        rows,
        "panel-artifacts",
        "No artifacts in this thread",
        thread,
        move |w, thread, id| {
            panel::open_tab(w, app, panel, thread, TabKey::Artifact(id.into()));
        },
    )
}

pub(super) fn artifact(owner: ViewOwner, artifact: &str, selected: Option<String>) -> El {
    let thread = owner.thread.clone();
    col()
        .test_id("panel-artifact")
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .child(artifact_manifest(
            owner.app,
            &thread,
            artifact,
            move |b, manifest| artifact_files(b, owner.clone(), manifest.clone(), selected.clone()),
        ))
}

pub(super) fn artifact_inline(app: App, thread: &str, artifact: &str, path: Option<String>) -> El {
    let fetch_thread = Arc::<str>::from(thread);
    preview_viewport()
        .test_id("inline-artifact")
        .p(8)
        .child(artifact_manifest(
            app,
            thread,
            artifact,
            move |b, manifest| {
                let initial = path
                    .clone()
                    .filter(|path| manifest.files.contains_key(path));
                let selected = b.signal(initial.or_else(|| single_file(manifest)));
                let chosen = manifest.clone();
                let thread = fetch_thread.clone();
                col()
                    .min_w(0)
                    .gap(6)
                    .child(artifact_entries(
                        manifest,
                        selected,
                        "inline-artifact",
                        |_, _| {},
                    ))
                    .child(keyed(
                        move |r| r.get(selected).unwrap_or_default(),
                        move |b, path| {
                            let Some(entry) = chosen.files.get(path).cloned() else {
                                return el();
                            };
                            let bytes = artifact_query(b, app, &thread, &chosen.id, path);
                            let path = path.clone();
                            col()
                                .min_w(0)
                                .test_id("inline-artifact-preview")
                                .child(loaded(bytes, "Loading artifact…", move |b, bytes| {
                                    if let Some(image) = artifact_image(&entry, bytes) {
                                        return image;
                                    }
                                    let content = artifact_text(bytes);
                                    artifact_preview(
                                        b,
                                        &entry,
                                        content,
                                        |b, value| {
                                            preview_markdown(
                                                b,
                                                app,
                                                prefix(value, SOURCE_PREVIEW_BYTES),
                                            )
                                        },
                                        |value| {
                                            let snippet: String =
                                                prefix(value, SOURCE_PREVIEW_BYTES)
                                                    .split_inclusive('\n')
                                                    .take(80)
                                                    .collect();
                                            artifact_source_preview(
                                                &snippet,
                                                source_language(&path),
                                            )
                                        },
                                    )
                                }))
                        },
                    ))
            },
        ))
}

fn artifact_manifest(
    app: App,
    thread: &str,
    artifact: &str,
    mut render: impl FnMut(&mut BuildCx<'_>, &Arc<ArtifactManifest>) -> El + 'static,
) -> View {
    let artifact = Arc::<str>::from(artifact);
    let thread = thread.to_owned();
    keyed(
        move |r| {
            ManifestSelection(r.with_row(app.data.threads, &thread, |thread| {
                thread.and_then(|thread| thread.artifacts.get(artifact.as_ref()).cloned())
            }))
        },
        move |b, manifest| {
            let Some(manifest) = &manifest.0 else {
                return status("Artifact unavailable");
            };
            render(b, manifest)
        },
    )
}

struct ManifestSelection(Option<Arc<ArtifactManifest>>);

impl PartialEq for ManifestSelection {
    fn eq(&self, other: &Self) -> bool {
        same_shared(&self.0, &other.0)
    }
}

impl fmt::Display for ManifestSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(manifest) => write!(f, "{}:{}", manifest.id, manifest.revision),
            None => f.write_str("missing"),
        }
    }
}

fn artifact_files(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    manifest: Arc<ArtifactManifest>,
    initial: Option<String>,
) -> El {
    let remembered = b.read(|r| owner.panel.anchor(r, &owner.thread, &owner.key));
    let initial = match remembered {
        Some(ViewAnchor::Item { id }) if manifest.files.contains_key(&id) => Some(id),
        _ => initial,
    };
    let selected = b.signal(initial.or_else(|| single_file(&manifest)));
    let chosen = manifest.clone();
    let selection_owner = owner.clone();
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
        .child(artifact_entries(
            &manifest,
            selected,
            "panel-artifact",
            move |w, path| {
                selection_owner.select(
                    w,
                    ViewAnchor::Item {
                        id: path.to_owned(),
                    },
                );
            },
        ))
        .child(separator())
        .child(keyed(
            move |r| r.get(selected).unwrap_or_default(),
            move |b, path| {
                let Some(entry) = chosen.files.get(path).cloned() else {
                    return status("Select an artifact file.");
                };
                let bytes = artifact_query(b, owner.app, &owner.thread, &chosen.id, path);
                let path = path.clone();
                let owner = owner.clone();
                col().grow(1.).basis(0).min_h(0).min_w(0).child(loaded(
                    bytes,
                    "Loading artifact…",
                    move |b, bytes| {
                        let owner = owner.clone();
                        let content = artifact_text(bytes);
                        let preview = artifact_image(&entry, bytes).unwrap_or_else(|| {
                            artifact_preview(
                                b,
                                &entry,
                                content,
                                |b, value| octara_markdown::markdown(b, value),
                                |value| code(value).text_wrap(TextWrap::Words).selectable(true),
                            )
                        });
                        let media_type = &entry.media_type;
                        let size = entry.size;
                        let evidence = match content {
                            Some(text) => ViewEvidence::Text {
                                snippet: format!("{path}\n{}", prefix(text, 12 * 1024)),
                            },
                            None if media_type.starts_with("image/") => ViewEvidence::Snapshot {
                                blob: entry.blob.clone(),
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
                                        button("Add reference")
                                            .sm()
                                            .ghost()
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

fn single_file(manifest: &ArtifactManifest) -> Option<String> {
    let mut paths = manifest.files.keys();
    paths.next().filter(|_| paths.next().is_none()).cloned()
}

fn artifact_entries(
    manifest: &ArtifactManifest,
    selected: Signal<Option<String>>,
    id: &'static str,
    on_select: impl Fn(&mut WriteCx<'_>, &str) + Clone + 'static,
) -> El {
    col()
        .max_h(144)
        .overflow_y(Overflow::Scroll)
        .children(manifest.files.iter().map(|(path, entry)| {
            let path = path.clone();
            let read_path = path.clone();
            let on_select = on_select.clone();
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
            .test_id(format!("{id}-file-{path}"))
            .style_with(move |r, style| {
                if r.with(selected, |current| current.as_ref() == Some(&read_path)) {
                    style.bg(ColorToken::SurfaceSelected)
                } else {
                    style
                }
            })
            .on_press(move |w| {
                w.set(selected, Some(path.clone()));
                on_select(w, &path);
            })
        }))
}

fn artifact_query(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    artifact: &str,
    path: &str,
) -> Resource<Arc<Vec<u8>>> {
    let thread = Arc::<str>::from(thread);
    let artifact = Arc::<str>::from(artifact);
    let path = Arc::<str>::from(path);
    query(
        b,
        app,
        |_| (),
        move |runtime, ()| {
            let thread = thread.clone();
            let artifact = artifact.clone();
            let path = path.clone();
            async move { runtime.artifact_file(&thread, &artifact, &path).await }
        },
    )
}

fn artifact_text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
}

fn artifact_source_preview(source: &str, language: &str) -> El {
    match paint_source(source, language) {
        Some(lines) => col().min_w(0).selectable(true).children(
            lines
                .into_iter()
                .map(|line| code(line).text_wrap(TextWrap::Words)),
        ),
        None => code(source).text_wrap(TextWrap::Words).selectable(true),
    }
}

fn artifact_image(entry: &ArtifactEntry, bytes: &[u8]) -> Option<El> {
    entry.media_type.starts_with("image/").then(|| {
        image_source(ImageSource::Encoded {
            bytes: Arc::from(bytes),
            mime: Some(Arc::from(entry.media_type.as_str())),
        })
        .object_fit(ObjectFit::ScaleDown)
        .label("Artifact image")
        .w(rel(1.0))
        .h(200)
    })
}

fn artifact_preview(
    b: &mut BuildCx<'_>,
    entry: &ArtifactEntry,
    content: Option<&str>,
    markdown: impl FnOnce(&mut BuildCx<'_>, &str) -> El,
    plain: impl FnOnce(&str) -> El,
) -> El {
    match content {
        Some(value) if entry.media_type == "text/markdown" => markdown(b, value),
        Some(value) => plain(value),
        None => status(format!("{} · {} B", entry.media_type, entry.size)),
    }
}
