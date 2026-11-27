mod draft;

use std::future::Future;

use octara::prelude::*;
use octoii_core::{agent::AgentPhase, llm::ReasoningEffort, permissions::Mode};

use super::{App, LaunchAgentAction, Section};
use crate::theme::AppearanceMode;

impl App {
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

    pub fn navigate(&self, w: &mut WriteCx<'_>, section: Section) {
        if section == Section::Settings {
            w.set(self.layout.settings_open, true);
            return;
        }
        w.set_if_changed(self.layout.settings_open, false);
        w.set(self.layout.section, section);
        if section != Section::Thread {
            w.set(self.layout.panel_open, false);
        }
        if w.get(self.layout.compact) {
            w.set(self.layout.sidebar_open, false);
        }
    }

    fn stash_draft(&self, w: &mut WriteCx<'_>) {
        if let Some(thread) = w.get(self.layout.current) {
            let draft = w.get(self.composer.text);
            w.mutate(self.composer.saved, |drafts| {
                if drafts.get(&thread) == Some(&draft) {
                    return false;
                }
                drafts.insert(thread, draft);
                true
            });
        }
    }

    fn begin_new(&self, w: &mut WriteCx<'_>) {
        self.stash_draft(w);
        self.navigate(w, Section::Thread);
        let catalog = w.get(self.data.catalog);
        if w.get(self.layout.current).is_some() {
            w.set(
                self.composer.new_thread.model,
                catalog.preferences.model().to_owned(),
            );
            w.set(self.composer.new_thread.mode, Mode::Default);
        }
        w.set(self.layout.current, None);
        w.set(self.layout.panel_open, false);
        w.set(self.layout.panel_filled, false);
        w.request_command_after_commit("octoii.focus");
    }

    pub fn select(&self, w: &mut WriteCx<'_>, id: &str) {
        self.navigate(w, Section::Thread);
        if w.get(self.layout.current).as_deref() == Some(id) {
            return;
        }
        self.stash_draft(w);
        let draft = w.read(|r| {
            r.with(self.composer.saved, |drafts| {
                drafts.get(id).cloned().unwrap_or_default()
            })
        });
        w.set(self.composer.text, draft);
        w.set(self.layout.current, Some(id.to_owned()));
        self.open_selection(w, id);
    }

    pub(super) fn open_selection(&self, w: &mut WriteCx<'_>, id: &str) {
        let runtime = self.runtime(w);
        let app = *self;
        let id = id.to_owned();
        let id_for_open = id.clone();
        let connection = runtime.clone();
        self.run(
            w,
            "Open thread",
            async move {
                runtime.open_thread(&id_for_open).await?;
                let snapshot = runtime.reactive().snapshot();
                Ok::<_, octoii_runtime::Error>(
                    snapshot
                        .threads
                        .get(&id_for_open)
                        .and_then(|thread| thread.meta.clone()),
                )
            },
            move |w, meta| {
                if w.get(app.layout.current).as_deref() == Some(&id) {
                    if let Some(meta) = meta {
                        w.set(app.composer.model, meta.model);
                        w.set(app.composer.mode, meta.mode);
                        w.set(app.composer.workspace, meta.workspace_id);
                    }
                    app.run(
                        w,
                        "Focus thread",
                        async move { connection.focus_thread(Some(id)).await },
                        |_, ()| {},
                    );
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
        let runtime = self.runtime(w);
        let thread = thread.to_owned();
        self.run(
            w,
            "Stop thread",
            async move { runtime.cancel(&thread).await },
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

    pub fn set_appearance(&self, w: &mut WriteCx<'_>, appearance: AppearanceMode) {
        w.set(self.appearance.theme.appearance(), appearance);
    }

    pub(crate) fn set_effort(&self, w: &mut WriteCx<'_>, model: String, effort: ReasoningEffort) {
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

pub(super) fn register_commands(b: &mut BuildCx<'_>, app: App, root: El) -> El {
    b.menus(move |r| {
        let thread = (r.get(app.layout.section) == Section::Thread)
            .then(|| r.get(app.layout.current))
            .flatten();
        let running = thread.as_deref().is_some_and(|id| {
            app.data.thread(r, id).is_some_and(|thread| {
                matches!(
                    thread.phase,
                    AgentPhase::RunningLlm | AgentPhase::RunningTools
                )
            })
        });
        vec![
            Menu {
                name: "File".into(),
                items: vec![
                    menu("New Thread", "octoii.new", "mod+n"),
                    menu("Settings…", "octoii.settings", "mod+,"),
                    menu("Close Window", "octoii.close", "mod+w"),
                ],
            },
            Menu {
                name: "View".into(),
                items: vec![
                    menu("Command Palette", "octoii.commands", "mod+k"),
                    menu("Toggle Sidebar", "octoii.sidebar", "mod+b"),
                    menu("Toggle Right Panel", "octoii.panel", "mod+\\"),
                ],
            },
            Menu {
                name: "Thread".into(),
                items: vec![
                    MenuItem::Action {
                        id: "octoii.changes".into(),
                        label: "Changes".into(),
                        enabled: thread.is_some(),
                        checked: None,
                        shortcut: None,
                    },
                    menu("Focus Composer", "octoii.focus", "mod+l"),
                    MenuItem::Action {
                        id: "octoii.stop".into(),
                        label: "Stop Work".into(),
                        enabled: running,
                        checked: None,
                        shortcut: Some("mod+.".into()),
                    },
                ],
            },
        ]
    });
    for (shortcut, command) in [
        ("mod+n", "octoii.new"),
        ("mod+,", "octoii.settings"),
        ("mod+k", "octoii.commands"),
        ("mod+b", "octoii.sidebar"),
        ("mod+\\", "octoii.panel"),
        ("mod+l", "octoii.focus"),
        ("mod+.", "octoii.stop"),
        ("mod+w", "octoii.close"),
    ] {
        b.on_chord(shortcut.parse().expect("valid app shortcut"), move |w| {
            w.request_command(command)
        });
    }
    root.on_command("octoii.new", move |w| app.begin_new(w))
        .on_command("octoii.settings", move |w| {
            app.navigate(w, Section::Settings)
        })
        .on_command("octoii.commands", move |w| {
            w.update(app.layout.commands_open, |open| *open = !*open)
        })
        .on_command("octoii.sidebar", move |w| {
            w.update(app.layout.sidebar_open, |open| *open = !*open)
        })
        .on_command("octoii.panel", move |w| {
            w.update(app.layout.panel_open, |open| *open = !*open)
        })
        .on_command("octoii.focus", move |w| w.focus("composer"))
        .on_command("octoii.changes", move |w| {
            if w.get(app.layout.section) == Section::Thread {
                crate::panel::open_changes(w, &app, None);
            }
        })
        .on_command("octoii.stop", move |w| {
            if let Some(thread) = w.get(app.layout.current) {
                app.stop(w, &thread);
            }
        })
        .on_command("octoii.close", |w| {
            if let Some(window) = w.window_id() {
                w.close_window(window);
            }
        })
        .on_command("navigation.back", move |w| {
            if w.get(app.layout.panel_open) {
                w.set(app.layout.panel_open, false);
            } else if w.get(app.layout.sidebar_open) && w.get(app.layout.compact) {
                w.set(app.layout.sidebar_open, false);
            } else {
                app.navigate(w, Section::Thread);
            }
        })
}

fn menu(label: &str, command: &str, shortcut: &str) -> MenuItem {
    MenuItem::Action {
        id: command.into(),
        label: label.into(),
        enabled: true,
        checked: None,
        shortcut: Some(shortcut.into()),
    }
}
