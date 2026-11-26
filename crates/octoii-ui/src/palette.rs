use octara::prelude::*;
use octara_kit::{command_palette, headless::Choice};

use crate::{
    App, Section,
    panel::{TabKey, open_tab},
    theme::{AppearanceMode, ThemePreset},
};

const PAGES: [(&str, &str, Section); 4] = [
    ("triage", "Needs you", Section::Triage),
    ("settings", "Settings", Section::Settings),
    ("automations", "Automations", Section::Automations),
    ("integrations", "Skills & MCP", Section::Integrations),
];
const APPEARANCES: [(&str, &str, AppearanceMode); 3] = [
    ("system", "System appearance", AppearanceMode::System),
    ("light", "Light appearance", AppearanceMode::Light),
    ("dark", "Dark appearance", AppearanceMode::Dark),
];

fn panels() -> [(TabKey, &'static str); 6] {
    [
        (TabKey::Changes, "Changes"),
        (TabKey::Files, "Files"),
        (TabKey::Terminals, "Terminal"),
        (TabKey::Browser, "Browser"),
        (TabKey::Surfaces, "Surface"),
        (TabKey::Artifacts, "Artifact"),
    ]
}

pub(crate) fn palette(b: &mut BuildCx<'_>, app: App) -> View {
    let open = b.binding(
        move |r| r.get(app.commands_open),
        move |w, open| w.set(app.commands_open, open),
    );
    let choices = b.derive_list(move |r| {
        let mut choices = vec![
            (
                "new".to_owned(),
                Choice::new("New thread").description("⌘N"),
            ),
            (
                "sync".to_owned(),
                Choice::new("Sync now").description("Daemon"),
            ),
        ];
        choices.extend(
            PAGES
                .into_iter()
                .map(|(id, title, _)| (id.into(), Choice::new(title))),
        );
        choices.extend(
            APPEARANCES
                .into_iter()
                .map(|(id, title, _)| (id.into(), Choice::new(title))),
        );
        choices.extend(ThemePreset::ALL.into_iter().map(|preset| {
            (
                format!("theme/{}", preset.label()),
                Choice::new(preset.label()).description("Theme"),
            )
        }));
        if r.get(app.current).is_some() {
            choices.extend(panels().into_iter().map(|(key, title)| {
                (
                    format!("panel/{key}"),
                    Choice::new(title).description("Open in right panel"),
                )
            }));
        }
        let catalog = r.get(app.data.catalog);
        choices.extend(catalog.threads.values().map(|thread| {
            let title = if thread.title.is_empty() {
                "Untitled thread"
            } else {
                &thread.title
            };
            let project = thread
                .workspace_id
                .as_ref()
                .and_then(|id| catalog.workspaces.get(id))
                .map_or("Thread", |workspace| &workspace.name);
            (
                format!("thread/{}", thread.id),
                Choice::new(title).description(project),
            )
        }));
        choices
    });
    command_palette(
        "command-palette",
        "Command palette",
        open,
        choices,
        move |w, command| match command.as_str() {
            "new" => w.request_command_after_commit("octoii.new"),
            "sync" => app.sync(w),
            _ => dispatch(w, app, &command),
        },
    )
}

fn dispatch(w: &mut WriteCx<'_>, app: App, command: &str) {
    if let Some((_, _, section)) = PAGES.into_iter().find(|(id, _, _)| *id == command) {
        app.navigate(w, section);
    } else if let Some((_, _, appearance)) =
        APPEARANCES.into_iter().find(|(id, _, _)| *id == command)
    {
        app.set_appearance(w, appearance);
    } else if let Some(thread) = command.strip_prefix("thread/") {
        app.select(w, thread);
    } else if let Some(name) = command.strip_prefix("theme/") {
        if let Some(preset) = ThemePreset::ALL
            .into_iter()
            .find(|preset| preset.label() == name)
        {
            crate::settings::apply_preset(w, app, preset);
        }
    } else if let Some(key) = command.strip_prefix("panel/")
        && let Some(thread) = w.get(app.current)
        && let Some((tab, _)) = panels().into_iter().find(|(tab, _)| tab.to_string() == key)
    {
        open_tab(w, app, &thread, tab);
    }
}
