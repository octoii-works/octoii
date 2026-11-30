use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    DialogState, KitLocale, choice_row, dialog,
    headless::{Choice, Collection, ComboboxState, SelectionModel},
    icon_button,
    theme::parts::{editor_style, option_list, option_row},
};
use octoii_core::{catalog::ThreadStatus, permissions::Mode, view::CardRef};
use octoii_ui_core::state::PalettePage;

use crate::{
    App, Section,
    bridge::thread_title_text,
    panel::{BUILTIN_TABS, PanelState, open_tab},
    theme::{AppearanceMode, ThemePreset},
};

const PAGES: [(&str, &str, Section); 2] = [
    ("settings", "Settings", Section::Settings),
    ("automations", "Automations", Section::Automations),
];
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
const SCROLL_ID: &str = "command-palette-scroll";

type Choices = Vec<(String, Choice)>;

fn submenu(command: &str) -> Option<PalettePage> {
    match command {
        "select-model" => Some(PalettePage::Models),
        "select-mode" => Some(PalettePage::Modes),
        "select-workspace" => Some(PalettePage::Workspaces),
        _ => None,
    }
}

fn page_heading(page: PalettePage) -> &'static str {
    match page {
        PalettePage::Main => "Commands",
        PalettePage::Models => "Model",
        PalettePage::Modes => "Permission mode",
        PalettePage::Workspaces => "Workspace",
    }
}

fn search_placeholder(page: PalettePage, locale: KitLocale) -> Arc<str> {
    Arc::from(match page {
        PalettePage::Main => locale.search_commands,
        PalettePage::Models => "Search models",
        PalettePage::Modes => "Search permission modes",
        PalettePage::Workspaces => "Search workspaces",
    })
}

fn page_choices(r: &mut ReadCx<'_>, app: App, page: PalettePage) -> Choices {
    match page {
        PalettePage::Main => Vec::new(),
        PalettePage::Models => r.with(app.composer.models, |models| {
            models
                .iter()
                .map(|model| (format!("model/{}", model.id), Choice::new(&model.id)))
                .collect()
        }),
        PalettePage::Modes => MODES
            .into_iter()
            .map(|(id, label, _)| (format!("mode/{id}"), Choice::new(label)))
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
                            Choice::new(&workspace.name).description(&checkout.root_path),
                        ))
                    })
                    .collect::<Choices>();
                rows.sort_by(|(_, left), (_, right)| left.label.cmp(&right.label));
                rows
            })
        }
    }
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
            Choice::new(thread_title_text(Some(thread))).description(project)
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
    dialog(DialogState::controlled(app.layout.commands_open.into()))
        .test_id("command-palette")
        .title("Command palette")
        .style_panel(|style| style.material(MaterialToken::Elevated).rounded_concentric())
        .content(move |b| {
            let locale = KitLocale::get(b);
            let query = b.signal(String::new());
            let choices = b.derive_list(move |r| {
                let page = r.get(page);
                let query = r.with(query, |query| query.trim().to_lowercase());
                if page == PalettePage::Main {
                    let recent = r.get(recent);
                    root_choices(r, app, threads, &recent, &query)
                } else {
                    let entries = page_choices(r, app, page);
                    let mut rows = Vec::new();
                    add_group(&mut rows, page_heading(page), entries, &query);
                    rows
                }
            });
            let selected = b.binding(
                |_| None,
                move |w, command: Option<String>| {
                    let Some(command) = command else {
                        return;
                    };
                    if let Some(submenu) = submenu(&command) {
                        w.set(page, submenu);
                        w.set(query, String::new());
                        return;
                    }
                    w.set(app.layout.commands_open, false);
                    w.update(recent, |recent| remember(recent, command.clone()));
                    dispatch(w, app, panel, &command);
                },
            );
            let collection = Collection::choices(b, choices);
            let available = b.memo(|_| true);
            let selection = SelectionModel::single(b, selected);
            let picker = ComboboxState::with_collection(b, collection, selection, query, available)
                .within_layer();
            b.watch(
                move |r| r.get(page),
                move |w, _, previous| {
                    if previous.is_some() {
                        picker.close(w);
                    }
                    picker.open(w);
                },
            );
            col()
                .gap(sp(2.0))
                .child(
                    row()
                        .align(AlignItems::Center)
                        .gap(sp(2.0))
                        .child(show(
                            move |r| r.get(page) != PalettePage::Main,
                            move |_| {
                                icon_button(icons::ARROW_LEFT)
                                    .label("Back to commands")
                                    .build()
                                    .test_id("command-palette-back")
                                    .preserve_focus_on_press()
                                    .on_press(move |w| {
                                        w.set(page, PalettePage::Main);
                                        w.set(query, String::new());
                                    })
                            },
                        ))
                        .child(
                            picker.input(
                                editor_style(input())
                                    .test_id("command-palette-search")
                                    .label(move |r: &mut ReadCx<'_>| {
                                        search_placeholder(r.get(page), locale)
                                    })
                                    .placeholder(move |r: &mut ReadCx<'_>| {
                                        search_placeholder(r.get(page), locale)
                                    })
                                    .grow(1.0)
                                    .autofocus(),
                            ),
                        ),
                )
                .child(show(
                    move |r| picker.is_open(r),
                    move |b| palette_options(b, picker, locale),
                ))
        })
        .into_view()
}

fn root_choices(
    r: &mut ReadCx<'_>,
    app: App,
    threads: ReadList<String, Choice>,
    recent: &[String],
    query: &str,
) -> Choices {
    let mut actions = vec![
        ("new".into(), Choice::new("New thread").description("⌘N")),
        (
            "select-workspace".into(),
            Choice::new("New thread in workspace"),
        ),
        ("select-model".into(), Choice::new("Switch model")),
        ("select-mode".into(), Choice::new("Switch permission mode")),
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
            actions.push(("archive".into(), Choice::new("Archive thread")));
        }
        actions.extend([
            ("compact".into(), Choice::new("Compact context")),
            ("copy-link".into(), Choice::new("Copy thread link")),
        ]);
        views.extend(BUILTIN_TABS.into_iter().map(|(key, title, _)| {
            let description = if title == "Changes" {
                "Workspace diff"
            } else {
                ""
            };
            (
                format!("panel/{key}"),
                Choice::new(title).description(description),
            )
        }));
    }
    if app.waiting_approval_count(r) > 0 {
        actions.insert(
            0,
            ("next-approval".into(), Choice::new("Next waiting approval")),
        );
    }
    let mut navigation = PAGES
        .into_iter()
        .map(|(id, title, _)| (id.into(), Choice::new(title)))
        .collect::<Choices>();
    navigation.push(("sync".into(), Choice::new("Sync now").description("Daemon")));
    let appearance = APPEARANCES
        .into_iter()
        .map(|(id, title, _)| (id.into(), Choice::new(title)))
        .chain(ThemePreset::ALL.into_iter().map(|preset| {
            (
                format!("theme/{}", preset.label()),
                Choice::new(preset.label()).description("Theme"),
            )
        }))
        .collect::<Choices>();
    let threads = r
        .keys(threads)
        .into_iter()
        .filter_map(|id| {
            r.get_row(threads, &id)
                .map(|choice| (format!("thread/{id}"), choice))
        })
        .collect::<Choices>();
    let groups = [
        ("Actions", actions),
        ("Views", views),
        ("Threads", threads),
        ("Navigation", navigation),
        ("Appearance", appearance),
    ];
    let mut rows = Vec::new();
    let recent_rows = recent
        .iter()
        .filter_map(|id| {
            if let Some((_, choice)) = groups
                .iter()
                .flat_map(|(_, items)| items)
                .find(|(key, _)| key == id)
            {
                return Some((id.clone(), choice.clone()));
            }
            let page = match id.split_once('/')?.0 {
                "model" => PalettePage::Models,
                "mode" => PalettePage::Modes,
                "workspace" => PalettePage::Workspaces,
                _ => return None,
            };
            page_choices(r, app, page)
                .into_iter()
                .find(|(key, _)| key == id)
        })
        .collect::<Choices>();
    add_group(&mut rows, "Recent", recent_rows, query);
    for (heading, entries) in groups {
        let fresh = entries.into_iter().filter(|(id, _)| !recent.contains(id));
        add_group(&mut rows, heading, fresh, query);
    }
    rows
}

fn add_group(
    rows: &mut Choices,
    heading: &'static str,
    entries: impl IntoIterator<Item = (String, Choice)>,
    query: &str,
) {
    let mut matched = entries
        .into_iter()
        .filter(|(_, choice)| {
            if query.is_empty() {
                return true;
            }
            let label = choice.label.to_lowercase();
            let description = choice.description.to_lowercase();
            query
                .split_whitespace()
                .all(|word| label.contains(word) || description.contains(word))
        })
        .peekable();
    if matched.peek().is_some() {
        rows.push((
            format!("heading/{heading}"),
            Choice::new(heading).disabled(true),
        ));
        rows.extend(matched);
    }
}

fn remember(recent: &mut Vec<String>, command: String) {
    recent.retain(|id| id != &command);
    recent.insert(0, command);
    recent.truncate(RECENT_LIMIT);
}

fn palette_options(b: &mut BuildCx<'_>, picker: ComboboxState<String>, locale: KitLocale) -> El {
    let collection = picker.collection();
    let geometry = b.signal(None::<LayoutBox>);
    collection.observe_virtual(b, SCROLL_ID, geometry);
    let list = picker
        .options_part(col().test_id("command-palette-list").label(locale.commands))
        .min_h(0.0)
        .shrink(1.0)
        .child(
            option_list(col().id(SCROLL_ID).observe_geometry(geometry)).child(virtual_each(
                collection.rows(),
                VirtualOptions {
                    estimated_row_height: 44.0,
                    ..Default::default()
                },
                move |b, key, choice| {
                    if let Some(heading) = key.strip_prefix("heading/") {
                        return text(heading)
                            .role(Role::Heading)
                            .px(sp(3.0))
                            .py(sp(2.0))
                            .text_size(FontSizeToken::Xs)
                            .text_weight(600)
                            .text_color(ColorToken::TextMuted);
                    }
                    let row =
                        choice_row(b, key, choice).test_id(format!("command-palette-option-{key}"));
                    let active = key.clone();
                    picker.option(
                        option_row(row).style_with(move |r, p| {
                            if collection.active(r).as_ref() == Some(&active) {
                                p.bg(ColorToken::SurfacePressed)
                            } else {
                                p
                            }
                        }),
                        key.clone(),
                    )
                },
            )),
        );
    col().shrink(1.0).min_h(0).child(list).child(show(
        move |r| collection.is_empty(r),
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

fn current_thread(r: &mut ReadCx<'_>, app: App) -> Option<String> {
    (r.get(app.layout.section) == Section::Thread)
        .then(|| r.get(app.layout.current))
        .flatten()
}

fn dispatch(w: &mut WriteCx<'_>, app: App, panel: PanelState, command: &str) {
    match command {
        "new" => w.request_command_after_commit("octoii.new"),
        "sync" => app.sync(w),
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
    if let Some((_, _, section)) = PAGES.into_iter().find(|(id, _, _)| *id == command) {
        app.navigate(w, section);
    } else if let Some((_, _, appearance)) =
        APPEARANCES.into_iter().find(|(id, _, _)| *id == command)
    {
        app.set_appearance(w, appearance);
    } else if let Some((kind, selected)) = command.split_once('/') {
        match kind {
            "thread" => app.select(w, selected),
            "workspace" => app.begin_new_in(w, selected.to_owned()),
            "model" => configure_thread(w, app, Configuration::Model(selected.to_owned())),
            "mode" => {
                if let Some((_, _, mode)) = MODES.into_iter().find(|(id, _, _)| *id == selected) {
                    configure_thread(w, app, Configuration::Mode(mode));
                }
            }
            "theme" => {
                if let Some(preset) = ThemePreset::ALL
                    .into_iter()
                    .find(|preset| preset.label() == selected)
                {
                    crate::settings::apply_preset(w, app, preset);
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
    w.request_service(
        ServiceRequest::WriteClipboard {
            items: vec![ClipboardItem::Text(CardRef::Thread(thread).url())],
        },
        move |w, result| {
            if result != ServiceOutcome::ClipboardWritten {
                app.report(w, "Could not copy the thread link");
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

    #[test]
    fn search_matches_description_and_removes_empty_groups() {
        let mut rows = Vec::new();
        add_group(
            &mut rows,
            "Views",
            [(
                "panel/changes".into(),
                Choice::new("Changes").description("Workspace diff"),
            )],
            "workspace diff",
        );
        add_group(
            &mut rows,
            "Actions",
            [("new".into(), Choice::new("New thread"))],
            "workspace diff",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "heading/Views");
        assert!(rows[0].1.disabled);
        assert_eq!(rows[1].0, "panel/changes");
    }
}
