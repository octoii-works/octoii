//! Window-local activity and reversible sidebar actions.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use octara::prelude::*;
use octoii_client::reactive::CatalogProjection;

use crate::{
    App, PlatformBridge, Section, ThreadNotification, ThreadNotificationKind,
    bridge::thread_title_text,
};

const UNDO_DURATION: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mutation {
    Archive,
    Delete { restore_selection: bool },
}

#[derive(Clone, PartialEq, Eq)]
pub struct ThreadUndo {
    sequence: u64,
    thread: String,
    action: Mutation,
}

impl ThreadUndo {
    pub fn label(&self) -> &'static str {
        match self.action {
            Mutation::Archive => "Archived",
            Mutation::Delete { .. } => "Deleted",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Activity {
    pub undo: Signal<Option<ThreadUndo>>,
    pub removing: Signal<BTreeMap<String, u64>>,
    pub resolved_approval: Signal<Option<String>>,
    pub window_active: Signal<bool>,
    unread: StateList<String, ()>,
    sequence: Signal<u64>,
}

impl Activity {
    pub(crate) fn new(b: &mut BuildCx<'_>) -> Self {
        Self {
            undo: b.signal(None),
            removing: b.signal(BTreeMap::new()),
            resolved_approval: b.signal(None),
            window_active: b.signal(true),
            unread: b.list(),
            sequence: b.signal(0),
        }
    }

    pub(crate) fn bind(self, b: &mut BuildCx<'_>, app: App, platform: &dyn PlatformBridge) {
        b.watch(
            move |r| SharedCatalog(r.get(app.data.catalog)),
            move |w, SharedCatalog(catalog), previous| {
                let Some(SharedCatalog(previous)) = previous else {
                    return;
                };
                let reading = w.read(|r| {
                    if r.get(self.window_active) && r.get(app.layout.section) == Section::Thread {
                        r.get(app.layout.current)
                    } else {
                        None
                    }
                });
                for id in previous
                    .threads
                    .keys()
                    .filter(|id| !catalog.threads.contains_key(*id))
                {
                    w.remove_row(self.unread, id);
                }
                for (id, after) in &catalog.threads {
                    let Some(before) = previous.threads.get(id) else {
                        continue;
                    };
                    if !after.archived && after.completed_turn > before.completed_turn {
                        if reading.as_deref() != Some(id) && w.get_row(self.unread, id).is_none() {
                            w.push_row(self.unread, id.clone(), ());
                        }
                        notify(w, app, id, ThreadNotificationKind::Completed);
                    }
                }
            },
        );
        b.watch(
            move |r| app.data.waiting_approvals(r),
            move |w, waiting, previous| {
                if let Some(previous) = previous {
                    for row in waiting {
                        let prior = previous.iter().find(|prior| prior.thread == row.thread);
                        if prior.is_none_or(|prior| {
                            prior
                                .request
                                .as_ref()
                                .zip(row.request.as_ref())
                                .is_some_and(|(old, new)| old != new)
                        }) {
                            notify(w, app, &row.thread, ThreadNotificationKind::Approval);
                        }
                    }
                }
            },
        );
        b.watch(
            move |r| {
                (r.get(self.window_active) && r.get(app.layout.section) == Section::Thread)
                    .then(|| r.get(app.layout.current))
                    .flatten()
            },
            move |w, selected, _| {
                if let Some(id) = selected {
                    w.remove_row(self.unread, id);
                }
            },
        );
        if let Some(mut activations) = platform.notification_activations() {
            b.spawn("Notification navigation", move |task| async move {
                loop {
                    let thread = activations.borrow_and_update().clone();
                    if let Some(thread) = thread
                        && task
                            .write(|w| {
                                let exists = w.with(app.data.catalog, |catalog| {
                                    catalog.threads.contains_key(&thread)
                                });
                                if exists {
                                    app.select(w, &thread);
                                }
                            })
                            .is_none()
                    {
                        break;
                    }
                    if activations.changed().await.is_err() {
                        break;
                    }
                }
            });
        }
    }

    fn notice(self, w: &mut WriteCx<'_>, thread: String, action: Mutation) -> ThreadUndo {
        let sequence = w.get(self.sequence) + 1;
        w.set(self.sequence, sequence);
        let notice = ThreadUndo {
            sequence,
            thread,
            action,
        };
        w.set(self.undo, Some(notice.clone()));
        notice
    }

    fn dismiss(self, w: &mut WriteCx<'_>, sequence: u64) {
        if w.with(self.undo, |undo| {
            undo.as_ref().is_some_and(|undo| undo.sequence == sequence)
        }) {
            w.set(self.undo, None);
        }
    }
}

#[derive(Clone)]
struct SharedCatalog(Arc<CatalogProjection>);

impl PartialEq for SharedCatalog {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

fn notify(w: &mut WriteCx<'_>, app: App, thread: &str, kind: ThreadNotificationKind) {
    let (platform, title) = w.read(|r| {
        let title = r.with_row(app.data.summaries, &thread.to_owned(), |row| {
            thread_title_text(row).to_owned()
        });
        (app.platform(r), title)
    });
    if let Err(error) = platform.notify_thread(ThreadNotification {
        thread_id: thread.to_owned(),
        title,
        kind,
    }) {
        app.report(w, error);
    }
}

impl App {
    pub fn waiting_approval_count(&self, r: &mut ReadCx<'_>) -> usize {
        let removing = r.get(self.activity.removing);
        if removing.is_empty() {
            return self.data.pending_approval_count(r);
        }
        self.data
            .pending_approvals(r)
            .iter()
            .filter(|id| !removing.contains_key(*id))
            .count()
    }

    pub fn is_unread(&self, r: &mut ReadCx<'_>, thread: &str) -> bool {
        r.with_row(self.activity.unread, &thread.to_owned(), |row| {
            row.is_some()
        })
    }

    pub fn is_removing(&self, r: &mut ReadCx<'_>, thread: &str) -> bool {
        r.with(self.activity.removing, |threads| {
            threads.contains_key(thread)
        })
    }

    pub fn next_approval(&self, w: &mut WriteCx<'_>) {
        let current = w.get(self.layout.current);
        let next = w.read(|r| {
            let waiting = self.data.pending_approvals(r);
            let removing = r.get(self.activity.removing);
            r.with(self.data.catalog, |catalog| {
                waiting
                    .into_iter()
                    .filter(|thread| !removing.contains_key(thread))
                    .min_by_key(|thread| {
                        (
                            current.as_ref() == Some(thread),
                            catalog.threads.get(thread).map(|row| row.updated_hlc),
                        )
                    })
            })
        });
        if let Some(thread) = next {
            self.select(w, &thread);
        }
    }

    pub fn archive_thread(&self, w: &mut WriteCx<'_>, thread: &str) {
        let runtime = self.runtime(w);
        let app = *self;
        let thread = thread.to_owned();
        self.run(
            w,
            "Archive thread",
            {
                let thread = thread.clone();
                async move { runtime.set_archived(&thread, true).await }
            },
            move |w, ()| {
                let notice = app.activity.notice(w, thread, Mutation::Archive);
                w.spawn_in(app.scope, "Dismiss archive undo", move |task| async move {
                    task.sleep(UNDO_DURATION).await;
                    task.write(|w| app.activity.dismiss(w, notice.sequence));
                });
            },
        );
    }

    pub fn remove_later(&self, w: &mut WriteCx<'_>, thread: &str) {
        let thread = thread.to_owned();
        if w.with(self.activity.removing, |removing| {
            removing.contains_key(&thread)
        }) {
            return;
        }
        let restore_selection = w.with(self.layout.current, |selected| {
            selected.as_ref() == Some(&thread)
        });
        if restore_selection {
            self.begin_new(w);
        }
        let notice =
            self.activity
                .notice(w, thread.clone(), Mutation::Delete { restore_selection });
        w.update(self.activity.removing, |removing| {
            removing.insert(thread.clone(), notice.sequence);
        });
        let runtime = self.runtime(w);
        let app = *self;
        w.spawn_in(
            self.scope,
            "Delete thread after undo expires",
            move |task| async move {
                task.sleep(UNDO_DURATION).await;
                let remove = task.write(|w| {
                    app.activity.dismiss(w, notice.sequence);
                    w.with(app.activity.removing, |removing| {
                        removing.get(&thread) == Some(&notice.sequence)
                    })
                });
                if remove == Some(true) {
                    let result = runtime.delete_thread(&thread).await;
                    task.write(|w| {
                        w.mutate(app.activity.removing, |removing| {
                            removing.remove(&thread).is_some()
                        });
                        if let Err(error) = result {
                            app.report(w, error);
                        }
                    });
                }
            },
        );
    }

    pub fn undo(&self, w: &mut WriteCx<'_>) {
        let Some(notice) = w.get(self.activity.undo) else {
            return;
        };
        w.set(self.activity.undo, None);
        match notice.action {
            Mutation::Archive => self.set_archived(w, &notice.thread, false),
            Mutation::Delete { restore_selection } => {
                w.mutate(self.activity.removing, |removing| {
                    removing.remove(&notice.thread).is_some()
                });
                if restore_selection && w.with(self.layout.current, Option::is_none) {
                    self.select(w, &notice.thread);
                }
            }
        }
    }

    pub fn begin_new_in(&self, w: &mut WriteCx<'_>, workspace: String) {
        self.begin_new(w);
        w.set(self.composer.workspace, Some(workspace));
    }
}
