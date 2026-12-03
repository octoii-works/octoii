mod draft;

use std::future::Future;

use octara::prelude::*;
use octara_modules::desktop_shell::{GetLaunchAtLogin, SetLaunchAtLogin};
use octoii_client::TurnOutcome;
use octoii_core::{agent::AgentPhase, llm::ReasoningEffort, permissions::Mode};

use crate::design::navigation::HistoryDirection;
use crate::theme::AppearanceMode;
use crate::{App, LaunchAgentAction, SettingsPage, SettingsRoute, WorkspaceRoute};

impl App {
    pub fn has_workbench(&self, r: &mut ReadCx<'_>) -> bool {
        let Some(thread) = r.get(self.layout.current) else {
            return r.get(self.composer.workspace).is_some();
        };
        if r.with_row(self.data.summaries, &thread, |row| {
            row.is_some_and(|summary| summary.workspace_id.is_some())
        }) {
            return true;
        }
        self.data
            .thread(r, &thread)
            .and_then(|view| {
                view.meta.as_ref().map(|meta| {
                    matches!(
                        meta.driver_binding,
                        octoii_core::driver::DriverBinding::External { .. }
                    )
                })
            })
            .unwrap_or(false)
    }

    pub fn report(&self, w: &mut WriteCx<'_>, error: impl ToString) {
        w.set(self.status.error, Some(error.to_string()));
    }

    pub fn run<T: 'static, E: std::fmt::Display + 'static>(
        &self,
        w: &mut WriteCx<'_>,
        label: &'static str,
        work: impl Future<Output = Result<T, E>> + 'static,
        done: impl FnOnce(&mut WriteCx<'_>, T) + 'static,
    ) {
        let app = *self;
        w.spawn_in(self.scope, label, move |task| async move {
            let result = work.await;
            task.write(move |w| match result {
                Ok(value) => done(w, value),
                Err(error) => app.report(w, error),
            });
        });
    }

    pub fn navigate(&self, w: &mut WriteCx<'_>, route: WorkspaceRoute) {
        if w.get(self.layout.section) != route {
            self.layout.workspace.push(w, route);
        }
        if w.get(self.layout.compact) {
            w.set(self.layout.sidebar_open, false);
        }
    }

    pub fn open_settings(&self, w: &mut WriteCx<'_>, page: SettingsPage) {
        let route = SettingsRoute::Page(page);
        let settings = self.layout.settings;
        if w.read(|r| settings.current(r)) != route {
            settings.push(w, route);
        }
    }

    pub fn travel(&self, w: &mut WriteCx<'_>, direction: HistoryDirection) {
        if direction.go(self.layout.workspace, w) {
            if w.get(self.layout.compact) {
                w.set(self.layout.sidebar_open, false);
            }
            w.request_command_after_commit("workbench.focus-route");
        }
    }

    pub fn travel_thread(&self, w: &mut WriteCx<'_>, direction: HistoryDirection) {
        if !direction.go(self.layout.thread_history, w) {
            return;
        }
        let target = w.read(|r| self.layout.thread_history.current(r));
        match target {
            Some(id) if !w.read(|r| self.is_removing(r, &id)) => {
                self.navigate(w, WorkspaceRoute::Thread);
                self.apply_thread_selection(w, &id);
            }
            _ => {
                self.apply_new_thread(w);
            }
        }
    }

    fn stash_draft(&self, w: &mut WriteCx<'_>) {
        if let Some(thread) = w.get(self.layout.current) {
            let draft = w.get(self.composer.text);
            w.mutate(self.composer.saved, |drafts| {
                if draft.is_empty() {
                    return drafts.remove(&thread).is_some();
                }
                if drafts.get(&thread) == Some(&draft) {
                    return false;
                }
                drafts.insert(thread, draft);
                true
            });
        }
    }

    pub fn begin_new(&self, w: &mut WriteCx<'_>) {
        if w.read(|r| self.layout.thread_history.current(r).is_some()) {
            self.layout.thread_history.push(w, None);
        }
        self.apply_new_thread(w);
    }

    fn apply_new_thread(&self, w: &mut WriteCx<'_>) {
        self.stash_draft(w);
        self.navigate(w, WorkspaceRoute::Thread);
        let catalog = w.get(self.data.catalog);
        if w.get(self.layout.current).is_some() {
            w.set(
                self.composer.new_thread.model,
                catalog.preferences.model().to_owned(),
            );
            w.set(self.composer.new_thread.mode, Mode::Default);
            let runtime = self.runtime(w);
            self.run(
                w,
                "Leave thread",
                async move { runtime.focus_thread(None).await },
                |_, ()| {},
            );
        }
        w.set_if_changed(self.layout.peek, None);
        w.set_if_changed(self.activity.resolved_approval, None);
        w.set(self.layout.current, None);
        w.set(self.layout.panel_open, false);
        w.set(self.layout.panel_filled, false);
        w.request_command_after_commit("octoii.focus");
    }

    pub fn select(&self, w: &mut WriteCx<'_>, id: &str) {
        if w.read(|r| self.is_removing(r, id)) {
            return;
        }
        self.navigate(w, WorkspaceRoute::Thread);
        if w.get(self.layout.current).as_deref() == Some(id) {
            return;
        }
        if w.read(|r| self.layout.thread_history.current(r).as_deref() != Some(id)) {
            self.layout.thread_history.push(w, Some(id.to_owned()));
        }
        self.apply_thread_selection(w, id);
    }

    fn apply_thread_selection(&self, w: &mut WriteCx<'_>, id: &str) {
        self.stash_draft(w);
        let draft = w.read(|r| {
            r.with(self.composer.saved, |drafts| {
                drafts.get(id).cloned().unwrap_or_default()
            })
        });
        w.set_if_changed(self.composer.text, draft);
        w.set_if_changed(self.layout.peek, None);
        w.set_if_changed(self.activity.resolved_approval, None);
        w.set(self.layout.current, Some(id.to_owned()));
        self.open_selection(w, id);
    }

    pub(super) fn open_selection(&self, w: &mut WriteCx<'_>, id: &str) {
        let runtime = self.runtime(w);
        let app = *self;
        let id = id.to_owned();
        self.run(
            w,
            "Focus thread",
            async move {
                runtime.focus_thread(Some(id.clone())).await?;
                let snapshot = runtime.reactive().snapshot();
                let meta = snapshot
                    .threads
                    .get(&id)
                    .and_then(|thread| thread.meta.clone());
                Ok::<_, octoii_client::Error>((id, meta))
            },
            move |w, (id, meta)| {
                if w.get(app.layout.current).as_deref() == Some(&id)
                    && let Some(meta) = meta
                {
                    w.set_if_changed(app.composer.model, meta.model);
                    w.set_if_changed(app.composer.mode, meta.mode);
                    w.set_if_changed(app.composer.workspace, meta.workspace_id);
                }
            },
        );
    }

    pub fn set_archived(&self, w: &mut WriteCx<'_>, thread: &str, archived: bool) {
        let runtime = self.runtime(w);
        let thread = thread.to_owned();
        self.run(
            w,
            "Set thread archive state",
            async move { runtime.set_archived(&thread, archived).await },
            |_, ()| {},
        );
    }

    pub fn stop(&self, w: &mut WriteCx<'_>, thread: &str) {
        let thread = thread.to_owned();
        if w.get_row(self.composer.stopping, &thread).is_some() {
            return;
        }
        let runtime = self.runtime(w);
        let mut updates = runtime.reactive().subscribe();
        let turn = updates
            .borrow()
            .threads
            .get(&thread)
            .and_then(|state| state.active_turn_id());
        w.push_row(self.composer.stopping, thread.clone(), ());
        let app = *self;
        w.spawn_in(self.scope, "Stop thread", move |task| async move {
            let result = runtime.cancel(&thread).await;
            if let (Ok(TurnOutcome::Queued), Some(turn)) = (&result, turn) {
                loop {
                    let running = updates
                        .borrow_and_update()
                        .threads
                        .get(&thread)
                        .is_some_and(|state| state.active_turn_id() == Some(turn));
                    if !running || updates.changed().await.is_err() {
                        break;
                    }
                }
            }
            task.write(|w| {
                w.remove_row(app.composer.stopping, &thread);
                if let Err(error) = result {
                    app.report(w, error);
                }
            });
        });
    }

    pub fn compact(&self, w: &mut WriteCx<'_>, thread: &str) {
        if w.read(|r| {
            self.data.thread(r, thread).is_some_and(|thread| {
                !matches!(thread.phase, AgentPhase::Idle | AgentPhase::Dormant)
            })
        }) {
            self.report(w, "Finish the current turn before compacting its context");
            return;
        }
        let runtime = self.runtime(w);
        let thread = thread.to_owned();
        self.run(
            w,
            "Compact thread",
            async move { runtime.compact(&thread).await },
            |_, _| {},
        );
    }

    pub fn sync(&self, w: &mut WriteCx<'_>) {
        let runtime = self.runtime(w);
        let status = self.status.last_sync;
        self.run(
            w,
            "Sync profile",
            async move { runtime.sync_now().await },
            move |w, ()| {
                w.set(status, Some("Just now".into()));
            },
        );
    }

    pub fn launch_agent(&self, w: &mut WriteCx<'_>, action: LaunchAgentAction) {
        let bridge = w.read(|r| self.platform(r));
        let app = *self;
        w.spawn_in(self.scope, "Manage LaunchAgent", move |task| async move {
            let result = task
                .background(move || {
                    match action {
                        LaunchAgentAction::Install => bridge.install_launch_agent(),
                        LaunchAgentAction::Uninstall => bridge.uninstall_launch_agent(),
                    }?;
                    bridge.launch_agent_installed()
                })
                .await;
            task.write(|w| match result {
                Ok(status) => w.set(app.status.launch_agent, status),
                Err(error) => app.report(w, error),
            });
        });
    }

    pub fn set_launch_at_login(&self, w: &mut WriteCx<'_>, enabled: bool) {
        let app = *self;
        w.call_module(SetLaunchAtLogin { enabled }, move |w, result| {
            if let Err(error) = result {
                app.report(w, format!("Cannot change launch at login: {error}"));
            }
            w.call_module(GetLaunchAtLogin, move |w, result| {
                w.set_if_changed(app.status.launch_at_login, result.ok());
            });
        });
    }

    pub fn set_appearance(&self, w: &mut WriteCx<'_>, appearance: AppearanceMode) {
        w.set(self.appearance.theme.appearance(), appearance);
    }

    pub fn set_effort(&self, w: &mut WriteCx<'_>, model: String, effort: ReasoningEffort) {
        if model.trim().is_empty() || w.get(self.composer.saving_effort) {
            return;
        }
        let runtime = self.runtime(w);
        let app = *self;
        w.set(self.composer.saving_effort, true);
        w.spawn_in(self.scope, "Set reasoning effort", move |task| async move {
            let result = runtime.set_model_defaults(model, Some(effort)).await;
            task.write(|w| {
                w.set(app.composer.saving_effort, false);
                if let Err(error) = result {
                    app.report(w, error);
                }
            });
        });
    }
}
