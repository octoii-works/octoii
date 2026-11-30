use std::{collections::BTreeMap, path::Path};

use octara::prelude::*;
use octara_kit::button;
use octoii_core::{
    advisory::{Advisory, AdvisoryKind, AdvisoryStatus},
    agent::InboxItem,
};

use crate::{App, Section, WorkspaceDestination, design::keyed_by};

#[ui]
pub(super) fn notices(b: &mut BuildCx<'_>, app: App) -> El {
    let entries = b.derive_list(move |r| {
        let current = r.get(app.layout.current);
        let project = current.as_ref().and_then(|id| app.data.workspace(r, id));
        let mut visible: BTreeMap<String, (Advisory, Option<String>)> =
            r.with(app.data.catalog, |catalog| {
                catalog
                    .advisories
                    .iter()
                    .filter(|(_, item)| match &item.kind {
                        AdvisoryKind::MigratedSourceRetained { workspace_id, .. } => project
                            .as_ref()
                            .is_some_and(|active| &active.id == workspace_id),
                        AdvisoryKind::StaleWorktree { thread_id, .. } => {
                            current.as_ref() == Some(thread_id)
                        }
                        AdvisoryKind::RateLimitRecovered { .. } => true,
                        AdvisoryKind::NeedsHandoff { .. }
                        | AdvisoryKind::OfflineMessageConflict { .. } => false,
                    })
                    .map(|(id, item)| (id.clone(), (item.clone(), None)))
                    .collect()
            });
        if let Some(thread) = current.as_ref()
            && let Some(view) = app.data.thread(r, thread)
        {
            visible.extend(
                view.advisories
                    .iter()
                    .map(|(id, item)| (id.clone(), (item.clone(), Some(thread.clone())))),
            );
        }
        visible
            .into_iter()
            .filter(|(_, (item, _))| item.status == AdvisoryStatus::Open)
            .collect::<Vec<_>>()
    });
    col().shrink_0().child(each(entries, move |_, id, notice| {
        let server_id = id.clone();
        el().child(keyed_by(
            "advisory",
            move |r| r.try_with(notice, |(item, thread)| (item.kind.clone(), thread.clone())),
            move |_, item| {
                let Some((kind, thread)) = item else {
                    return el();
                };
                let (message, local_path) = match kind {
                    AdvisoryKind::MigratedSourceRetained {
                        host, root_path, ..
                    } => ("Source checkout retained", Some((*host, root_path.clone()))),
                    AdvisoryKind::StaleWorktree { host, path, .. } => {
                        ("Inactive worktree retained", Some((*host, path.clone())))
                    }
                    AdvisoryKind::RateLimitRecovered { .. } => {
                        ("Provider is available again", None)
                    }
                    AdvisoryKind::NeedsHandoff { .. } => {
                        ("The thread needs a new provider session", None)
                    }
                    AdvisoryKind::OfflineMessageConflict { .. } => {
                        ("Review the queued message before sending", None)
                    }
                };
                let action = if let Some((host, path)) = local_path {
                    button("View source")
                        .sm()
                        .ghost()
                        .build()
                        .on_press(move |w| {
                            if w.read(|r| app.local_device(r)) == host {
                                let platform = w.read(|r| app.platform(r));
                                if let Err(error) = platform
                                    .open_workspace(Path::new(&path), WorkspaceDestination::Folder)
                                {
                                    app.report(w, error);
                                }
                            } else {
                                app.navigate(w, Section::Settings);
                            }
                        })
                } else {
                    let queued = matches!(kind, AdvisoryKind::OfflineMessageConflict { .. });
                    button(if queued {
                        "Review message"
                    } else {
                        "Open settings"
                    })
                    .sm()
                    .ghost()
                    .build()
                    .on_press(move |w| {
                        if queued {
                            w.request_command("octoii.focus");
                        } else {
                            app.navigate(w, Section::Settings);
                        }
                    })
                };
                let thread = thread.clone();
                let id = server_id.clone();
                let keep = button("Keep").sm().ghost().build().on_press(move |w| {
                    let runtime = app.runtime(w);
                    let thread = thread.clone();
                    let id = id.clone();
                    app.run(
                        w,
                        "Keep advisory",
                        async move {
                            match thread {
                                Some(thread) => {
                                    runtime.queue(&thread, InboxItem::KeepAdvisory { id }).await
                                }
                                None => runtime.keep_catalog_advisory(id).await,
                            }
                        },
                        |_, ()| {},
                    );
                });
                row()
                    .test_id(format!("advisory-{server_id}"))
                    .items_center()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .bg(ColorToken::AccentSubtle)
                    .child((text(message).grow(1.0).text_sm(), action, keep))
            },
        ))
    }))
}
