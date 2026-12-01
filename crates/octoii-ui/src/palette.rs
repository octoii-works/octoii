use std::collections::BTreeMap;

use octara::prelude::*;
use octara_kit::{
    KitLocale,
    overlay::command_palette::{Command, CommandPaletteState, command_palette},
};
use octoii_core::{catalog::ThreadStatus, permissions::Mode, view::CardRef};
use octoii_ui_core::{SettingsPage, WorkspaceRoute, design::keyed_by, state::PalettePage};

use crate::{
    App,
    bridge::{SpendingCache, host_name, thread_title_text, token_count, workspace_root},
    panel::{BUILTIN_TABS, PanelState, open_tab},
    theme::AppearanceMode,
};

const APPEARANCES: [(&str, &str, AppearanceMode); 3] = [
    ("system", "System appearance", AppearanceMode::System),
    ("light", "Light appearance", AppearanceMode::Light),
    ("dark", "Dark appearance", AppearanceMode::Dark),
];
const MODES: [(&str, &str, Mode); 4] = [
    ("default", "Default", Mode::Default),
    ("auto", "Auto", Mode::Auto),
    ("full-access", "Full access", Mode::FullAccess),
    ("plan", "Plan", Mode::Plan),
];
const RECENT_LIMIT: usize = 8;
const BACK: &str = "back";

type Commands = Vec<(String, Command)>;

fn submenu(command: &str) -> Option<PalettePage> {
    match command {
        "select-model" | "info/model" => Some(PalettePage::Models),
        "select-mode" => Some(PalettePage::Modes),
        "select-workspace" => Some(PalettePage::Workspaces),
        "thread-info" => Some(PalettePage::ThreadInfo),
        _ => None,
    }
}

fn page_heading(page: PalettePage) -> &'static str {
    match page {
        PalettePage::Main => "Commands",
        PalettePage::Models => "Model",
        PalettePage::Modes => "Permission mode",
        PalettePage::Workspaces => "Workspace",
        PalettePage::ThreadInfo => "Thread info",
    }
}

fn search_placeholder(page: PalettePage, locale: KitLocale) -> &'static str {
    match page {
        PalettePage::Main => locale.search_commands,
        PalettePage::Models => "Search models",
        PalettePage::Modes => "Search permission modes",
        PalettePage::Workspaces => "Search workspaces",
        PalettePage::ThreadInfo => "Filter thread info",
    }
}

fn page_commands(r: &mut ReadCx<'_>, app: App, page: PalettePage) -> Commands {
    match page {
        PalettePage::Main => Vec::new(),
        PalettePage::Models => r.with(app.composer.models, |models| {
            models
                .iter()
                .map(|model| (format!("model/{}", model.id), Command::new(&model.id)))
                .collect()
        }),
        PalettePage::Modes => MODES
            .into_iter()
            .map(|(id, label, _)| (format!("mode/{id}"), Command::new(label)))
            .collect(),
        PalettePage::Workspaces => {
            let local = app.local_device(r);
            r.with(app.data.catalog, |catalog| {
                let mut rows = catalog
                    .workspaces
                    .values()
                    .filter_map(|workspace| {
                        let (_, checkout) = workspace.select_checkout(local)?;
                        Some((
                            format!("workspace/{}", workspace.id),
                            Command::new(&workspace.name).description(&checkout.root_path),
                        ))
                    })
                    .collect::<Commands>();
                rows.sort_by(|(_, left), (_, right)| left.label.cmp(&right.label));
                rows
            })
        }
        PalettePage::ThreadInfo => thread_info_commands(r, app),
    }
}

fn thread_info_commands(r: &mut ReadCx<'_>, app: App) -> Commands {
    let Some(thread_id) = current_thread(r, app) else {
        return vec![(
            "info/none".into(),
            Command::new("No active thread").description("Select or start a thread first"),
        )];
    };
    let mut rows = vec![(
        format!("copy/{thread_id}"),
        Command::new(format!("ID: {thread_id}")).description("Copy thread ID"),
    )];
    if let Some(workspace) = app.data.workspace(r, &thread_id) {
        let host = host_name(r, app, &workspace);
        let path = workspace_root(r, app, &thread_id).or_else(|| {
            workspace
                .select_checkout(app.local_device(r))
                .map(|(_, checkout)| checkout.root_path.clone())
        });
        let description = match &path {
            Some(path) => format!("{host} · {path} (copy path)"),
            None => host,
        };
        let key = path.map_or_else(|| "info/workspace".into(), |p| format!("copy/{p}"));
        rows.push((
            key,
            Command::new(format!("Workspace: {}", workspace.name)).description(description),
        ));
    }
    if let Some(projection) = app.data.thread(r, &thread_id) {
        if let Some(meta) = projection.meta.as_ref() {
            rows.push((
                "info/model".into(),
                Command::new(format!("Model: {}", meta.model)).description("Switch model"),
            ));
        }
        let mut cache = SpendingCache::default();
        if let Some(spending) = cache.update(&projection) {
            let total = spending
                .usage
                .input_tokens
                .saturating_add(spending.usage.output_tokens);
            let cost = spending
                .usage
                .cost_nanodollars
                .map(|nanos| format!(" · ${:.4}", nanos as f64 / 1_000_000_000.0))
                .unwrap_or_default();
            let context = spending
                .context
                .map(|ctx| format!(" · context {}", token_count(ctx)))
                .unwrap_or_default();
            rows.push((
                "info/usage".into(),
                Command::new(format!("Tokens: {}{cost}", token_count(total))).description(format!(
                    "{} in / {} out{context}",
                    token_count(spending.usage.input_tokens),
                    token_count(spending.usage.output_tokens),
                )),
            ));
        }
        rows.push((
            "info/events".into(),
            Command::new(format!("Activity: {} events", projection.events.len()))
                .description(format!("Phase: {:?}", projection.phase)),
        ));
    }
    rows.push((
        "copy-link".into(),
        Command::new("Copy thread link").description(CardRef::Thread(thread_id).url()),
    ));
    rows
}

pub(crate) fn palette(b: &mut BuildCx<'_>, app: App) -> View {
    let panel = PanelState::from_context(b);
    let recent = b.persisted("octoii.palette-recent", Vec::<String>::new);
    let projects = b.memo(move |r| {
        r.with(app.data.catalog, |catalog| {
            catalog
                .workspaces
                .iter()
                .map(|(id, workspace)| (id.clone(), workspace.name.clone()))
                .collect::<BTreeMap<_, _>>()
        })
    });
    let threads = app
        .data
        .summaries
        .read_only()
        .filter_with(b, app.activity.removing, |thread, removing| {
            !removing.contains_key(&thread.id)
        })
        .sort_by(b, |thread| thread_title_text(Some(thread)).to_lowercase())
        .map_with(b, projects, |thread, projects| {
            let project = thread
                .workspace_id
                .as_ref()
                .and_then(|id| projects.get(id))
                .map_or("", String::as_str);
            Command::new(thread_title_text(Some(thread))).description(project)
        });
    let page = app.layout.palette_page;
    b.watch(
        move |r| r.get(app.layout.commands_open),
        move |w, open, _| {
            if !open {
                w.set_if_changed(page, PalettePage::Main);
            }
        },
    );
    keyed_by(
        "command-palette-page",
        move |r| r.get(page),
        move |b, &current| {
            let locale = KitLocale::get(b);
            b.provide(KitLocale {
                search_commands: search_placeholder(current, locale),
                ..locale
            });
            let commands = b.derive_list(move |r| {
                if !r.get(app.layout.commands_open) {
                    return Vec::new();
                }
                if current == PalettePage::Main {
                    let recent = r.get(recent);
                    root_commands(r, app, threads, &recent)
                } else {
                    let mut commands = page_commands(r, app, current);
                    for (_, command) in &mut commands {
                        command.group = page_heading(current).into();
                    }
                    commands.push((BACK.into(), Command::new("Back to commands")));
                    commands
                }
            });
            let state = CommandPaletteState::new(
                b,
                app.layout.commands_open,
                commands,
                move |w, command| {
                    let next = if command == BACK {
                        Some(PalettePage::Main)
                    } else {
                        submenu(&command)
                    };
                    if let Some(next) = next {
                        // Kit closes after a selection. Start a fresh search in the next page.
                        w.set(page, next);
                        w.set(app.layout.commands_open, true);
                    } else {
                        w.update(recent, |recent| remember(recent, command.clone()));
                        dispatch(w, app, panel, &command);
                    }
                },
            );
            command_palette(state).title("Command palette").build()
        },
    )
}

fn root_commands(
    r: &mut ReadCx<'_>,
    app: App,
    threads: ReadList<String, Command>,
    recent: &[String],
) -> Commands {
    let mut actions = vec![
        (
            "new".into(),
            Command::new("New thread").description("Cmd+N"),
        ),
        (
            "select-workspace".into(),
            Command::new("New thread in workspace"),
        ),
        ("select-model".into(), Command::new("Switch model")),
        ("select-mode".into(), Command::new("Switch permission mode")),
    ];
    let mut views = Vec::new();
    if let Some(thread) = current_thread(r, app) {
        if r.with_row(app.data.summaries, &thread, |summary| {
            summary.is_some_and(|summary| {
                !summary.archived
                    && !matches!(
                        summary.status,
                        ThreadStatus::Running | ThreadStatus::WaitingApproval
                    )
            })
        }) {
            actions.push(("archive".into(), Command::new("Archive thread")));
        }
        actions.extend([
            (
                "thread-info".into(),
                Command::new("Thread info").description("ID, workspace, tokens, debug"),
            ),
            ("compact".into(), Command::new("Compact context")),
            ("copy-link".into(), Command::new("Copy thread link")),
        ]);
        views.extend(BUILTIN_TABS.into_iter().map(|(key, title, _)| {
            let description = if title == "Changes" {
                "Workspace diff"
            } else {
                ""
            };
            (
                format!("panel/{key}"),
                Command::new(title).description(description),
            )
        }));
    }
    if app.waiting_approval_count(r) > 0 {
        actions.insert(
            0,
            (
                "next-approval".into(),
                Command::new("Next waiting approval"),
            ),
        );
    }
    let navigation = vec![
        ("settings".into(), Command::new("Settings")),
        ("automations".into(), Command::new("Automations")),
        (
            "sync".into(),
            Command::new("Sync now").description("Daemon"),
        ),
    ];
    let appearance = APPEARANCES
        .into_iter()
        .map(|(id, title, _)| (id.into(), Command::new(title)))
        .collect::<Commands>();
    let threads = r
        .keys(threads)
        .into_iter()
        .filter_map(|id| {
            r.get_row(threads, &id)
                .map(|choice| (format!("thread/{id}"), choice))
        })
        .collect::<Commands>();
    let groups = [
        ("Actions", actions),
        ("Views", views),
        ("Threads", threads),
        ("Navigation", navigation),
        ("Appearance", appearance),
    ];
    let current = groups.iter().flat_map(|(_, items)| items);
    let recent_commands = recent.iter().filter_map(|id| {
        let command = if let Some((_, command)) = current.clone().find(|(key, _)| key == id) {
            command.clone()
        } else {
            let page = match id.split_once('/')?.0 {
                "model" => PalettePage::Models,
                "mode" => PalettePage::Modes,
                "workspace" => PalettePage::Workspaces,
                _ => return None,
            };
            let (_, command) = page_commands(r, app, page)
                .into_iter()
                .find(|(key, _)| key == id)?;
            command
        };
        Some((id.clone(), command.group("Recent")))
    });
    let mut commands: Commands = recent_commands.collect();
    commands.extend(groups.into_iter().flat_map(|(group, items)| {
        items
            .into_iter()
            .filter(|(key, _)| !recent.contains(key))
            .map(move |(key, command)| (key, command.group(group)))
    }));
    commands
}

fn remember(recent: &mut Vec<String>, command: String) {
    recent.retain(|id| id != &command);
    recent.insert(0, command);
    recent.truncate(RECENT_LIMIT);
}

fn current_thread(r: &mut ReadCx<'_>, app: App) -> Option<String> {
    r.get(app.layout.section)
        .has_thread()
        .then(|| r.get(app.layout.current))
        .flatten()
}

fn dispatch(w: &mut WriteCx<'_>, app: App, panel: PanelState, command: &str) {
    match command {
        "new" => w.request_command_after_commit("octoii.new"),
        "sync" => app.sync(w),
        "settings" => app.open_settings(w, SettingsPage::General),
        "automations" => app.navigate(w, WorkspaceRoute::Automations),
        "next-approval" => app.next_approval(w),
        "archive" | "compact" | "copy-link" => {
            if let Some(thread) = w.read(|r| current_thread(r, app)) {
                match command {
                    "archive" => app.archive_thread(w, &thread),
                    "compact" => app.compact(w, &thread),
                    _ => copy_thread_link(w, app, thread),
                }
            }
        }
        _ => dispatch_option(w, app, panel, command),
    }
}

fn dispatch_option(w: &mut WriteCx<'_>, app: App, panel: PanelState, command: &str) {
    if let Some((_, _, appearance)) = APPEARANCES.into_iter().find(|(id, _, _)| *id == command) {
        app.set_appearance(w, appearance);
    } else if let Some((kind, selected)) = command.split_once('/') {
        match kind {
            "thread" => app.select(w, selected),
            "workspace" => app.begin_new_in(w, selected.to_owned()),
            "model" => configure_thread(w, app, Configuration::Model(selected.to_owned())),
            "copy" => copy_text(w, app, selected.to_owned()),
            "mode" => {
                if let Some((_, _, mode)) = MODES.into_iter().find(|(id, _, _)| *id == selected) {
                    configure_thread(w, app, Configuration::Mode(mode));
                }
            }
            "panel" => {
                if let Some(thread) = w.read(|r| current_thread(r, app))
                    && let Some((tab, _, _)) = BUILTIN_TABS
                        .into_iter()
                        .find(|(tab, _, _)| tab.to_string() == selected)
                {
                    open_tab(w, app, panel, &thread, tab);
                }
            }
            _ => {}
        }
    }
}

enum Configuration {
    Model(String),
    Mode(Mode),
}

fn configure_thread(w: &mut WriteCx<'_>, app: App, change: Configuration) {
    let Some(thread) = w.read(|r| current_thread(r, app)) else {
        match change {
            Configuration::Model(model) => w.set(app.composer.new_thread.model, model),
            Configuration::Mode(mode) => w.set(app.composer.new_thread.mode, mode),
        }
        return;
    };
    let (model, mode) = match &change {
        Configuration::Model(model) => (model.clone(), w.get(app.composer.mode)),
        Configuration::Mode(mode) => (w.get(app.composer.model), *mode),
    };
    let runtime = app.runtime(w);
    let target = thread.clone();
    app.run(
        w,
        "Configure thread",
        async move { runtime.configure_thread(&target, model, mode).await },
        move |w, ()| {
            if w.get(app.layout.current).as_deref() == Some(&thread) {
                match change {
                    Configuration::Model(model) => w.set(app.composer.model, model),
                    Configuration::Mode(mode) => w.set(app.composer.mode, mode),
                }
            }
        },
    );
}

fn copy_thread_link(w: &mut WriteCx<'_>, app: App, thread: String) {
    copy_text(w, app, CardRef::Thread(thread).url());
}

fn copy_text(w: &mut WriteCx<'_>, app: App, text: String) {
    w.request_service(
        ServiceRequest::WriteClipboard {
            items: vec![ClipboardItem::Text(text)],
        },
        move |w, result| {
            if result != ServiceOutcome::ClipboardWritten {
                app.report(w, "Could not copy to the clipboard");
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_commands_are_unique_ordered_and_bounded() {
        let mut recent = (0..RECENT_LIMIT).map(|index| index.to_string()).collect();
        remember(&mut recent, "3".into());
        remember(&mut recent, "new".into());
        assert_eq!(recent, ["new", "3", "0", "1", "2", "4", "5", "6"]);
    }
}
