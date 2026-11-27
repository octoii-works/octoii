use octara::prelude::*;
use octara_kit::{
    KitLocale, choice_row,
    headless::{Choice, ComboboxState, DialogState, Selection},
    parts::{editor_style, option_list, option_row},
};
use std::collections::BTreeMap;

use crate::{
    App, Section,
    design::modal::modal,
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
        move |r| r.get(app.layout.commands_open),
        move |w, open| w.set(app.layout.commands_open, open),
    );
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
        .sort_by(b, |thread| thread.id.clone())
        .map_with(b, projects, |thread, projects| {
            let title = if thread.title.is_empty() {
                "Untitled thread"
            } else {
                &thread.title
            };
            let project = thread
                .workspace_id
                .as_ref()
                .and_then(|id| projects.get(id))
                .map_or("Thread", String::as_str);
            Choice::new(title).description(project)
        });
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
        if r.get(app.layout.current).is_some() {
            choices.extend(panels().into_iter().map(|(key, title)| {
                (
                    format!("panel/{key}"),
                    Choice::new(title).description("Open in right panel"),
                )
            }));
        }
        choices.extend(r.keys(threads).into_iter().filter_map(|id| {
            r.get_row(threads, &id)
                .map(|choice| (format!("thread/{id}"), choice))
        }));
        choices
    });
    let dialog = DialogState::controlled(open);
    modal("command-palette", "Command palette", dialog, move |b| {
        let locale = KitLocale::get(b);
        let selected = b.binding(
            |_| None,
            move |w, command: Option<String>| {
                if let Some(command) = command {
                    dialog.set_open(w, false);
                    match command.as_str() {
                        "new" => w.request_command_after_commit("octoii.new"),
                        "sync" => app.sync(w),
                        _ => dispatch(w, app, &command),
                    }
                }
            },
        );
        let picker = ComboboxState::new(b, choices, Selection::Single(selected)).within_layer();
        b.watch(
            move |r| !picker.collection().is_empty(r),
            move |w, available, _| {
                if *available {
                    picker.open(w);
                }
            },
        );
        col()
            .gap(sp(2.0))
            .child(
                picker.input(
                    editor_style(input())
                        .test_id("command-palette-search")
                        .label(locale.search_commands)
                        .placeholder(locale.search_commands)
                        .autofocus(),
                ),
            )
            .child(show(
                move |r| picker.is_open(r),
                move |b| palette_options(b, picker, locale),
            ))
    })
}

fn palette_options(b: &mut BuildCx<'_>, picker: ComboboxState<String>, locale: KitLocale) -> El {
    let collection = picker.collection();
    let list = picker.virtual_options(
        b,
        option_list(col().test_id("command-palette-list").label(locale.commands)),
        VirtualOptions {
            estimated_row_height: 44.0,
            ..Default::default()
        },
        move |b, key, choice| {
            let row = choice_row(b, key, choice).test_id(format!("command-palette-option-{key}"));
            let key = key.clone();
            option_row(row).style_with(move |r, p| {
                if collection.active(r).as_ref() == Some(&key) {
                    p.bg(ColorToken::SurfacePressed)
                } else {
                    p
                }
            })
        },
    );
    col().shrink(1.0).min_h(0).child(list).child(show(
        move |r| r.len(collection.rows()) == 0,
        move |_| {
            text(locale.no_results)
                .test_id("command-palette-empty")
                .px(sp(3.0))
                .py(sp(2.0))
                .text_size(FontSizeToken::Sm)
                .text_color(ColorToken::TextMuted)
        },
    ))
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
        && let Some(thread) = w.get(app.layout.current)
        && let Some((tab, _)) = panels().into_iter().find(|(tab, _)| tab.to_string() == key)
    {
        open_tab(w, app, &thread, tab);
    }
}
