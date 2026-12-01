use std::{cmp::Reverse, collections::BTreeMap, path::Path};

use octara::prelude::*;
use octara_kit::button;
use octoii_core::{
    advisory::{Advisory, AdvisoryKind, AdvisoryStatus},
    agent::InboxItem,
};
use octoii_ui_core::SettingsPage;

use crate::{App, WorkspaceDestination, design::keyed_by};

#[ui]
pub(super) fn notices(b: &mut BuildCx<'_>, app: App) -> El {
    let entries = b.memo(move |r| {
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
        let mut visible = visible
            .into_iter()
            .filter(|(_, (item, _))| item.status == AdvisoryStatus::Open)
            .collect::<Vec<_>>();
        visible.sort_by_key(|(_, (item, _))| Reverse(item.created_hlc));
        visible
    });
    let cursor = b.signal(0usize);
    let slot = b.memo(move |r| {
        let index = r.get(cursor);
        r.with(entries, |items| {
            let index = index % items.len().max(1);
            items
                .get(index)
                .map(|(id, (advisory, thread))| (id.clone(), advisory.kind.clone(), thread.clone()))
        })
    });
    col()
        .test_id("sidebar-advisory-slot")
        .shrink(0.0)
        .child(keyed_by(
            "sidebar-advisory",
            move |r| r.get(slot),
            move |_, item| {
                let Some((server_id, kind, thread)) = item else {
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
                                app.open_settings(w, SettingsPage::General);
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
                            app.open_settings(w, SettingsPage::General);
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
                col()
                    .test_id(format!("advisory-{server_id}"))
                    .role(Role::Status)
                    .px(6.0)
                    .py(4.0)
                    .gap(2.0)
                    .border_t(1.0)
                    .border_color(crate::design::workbench::HAIRLINE)
                    .child((
                        text(message)
                            .text_size(12.0)
                            .max_lines(2)
                            .text_overflow(TextOverflow::Ellipsis),
                        row().align(AlignItems::Center).gap(2.0).child((
                            action,
                            keep,
                            show(
                                move |r| r.with(entries, |items| items.len() > 1),
                                move |_| {
                                    button(move |r: &mut ReadCx<'_>| {
                                        let index = r.get(cursor);
                                        r.with(entries, |items| {
                                            format!(
                                                "{}/{}",
                                                index % items.len().max(1) + 1,
                                                items.len()
                                            )
                                        })
                                    })
                                    .sm()
                                    .ghost()
                                    .build()
                                    .test_id("sidebar-advisory-next")
                                    .label("Next advisory")
                                    .on_press(move |w| {
                                        w.update(cursor, |index| *index = index.wrapping_add(1))
                                    })
                                },
                            ),
                        )),
                    ))
            },
        ))
}
