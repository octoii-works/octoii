use octara::{
    model::input::{Chord, Key, KeyEvent, Modifiers},
    prelude::*,
};
use octoii_core::{
    memory::{MemoryScope, MemorySummary},
    schedule::{ScheduleRunStatus, ScheduleSource, ScheduleView},
};

use crate::{
    design::{
        controls::{ActionTone, frameless_search, keycap, toggle_switch},
        tokens::{SPACE_6, SPACE_8, SPACE_16},
    },
    model::{ACTIONS, BindingSource},
    settings::{
        Context, Projected, SettingsAction, ShortcutSettings, card, hint, protected_request,
        request, row, search, secondary, section, status,
    },
};

#[ui]
pub(super) fn shortcuts(b: &mut BuildCx<'_>, cx: &Context) -> El {
    let query = b.signal(String::new());
    let snapshot = cx.snapshot;
    let send = cx.clone();
    section()
        .child(card(
            "settings-keybindings",
            "Keybindings",
            [
                hstack()
                    .padding(Edges::xy(SPACE_16, SPACE_8))
                    .child(frameless_search(
                        b,
                        "settings-keybindings-search",
                        "Find a shortcut",
                        "Find an action",
                        query.into(),
                    )),
                vstack().child(keyed(
                    move |r| {
                        let filter = r.get(query);
                        Projected(r.with(snapshot, |s| {
                            let rows = if s.shortcuts.is_empty() {
                                ACTIONS
                                    .iter()
                                    .map(|action| ShortcutSettings {
                                        action: action.id.into(),
                                        title: action.title.into(),
                                        chord: action
                                            .shortcut
                                            .map(|shortcut| shortcut.sequence.join(" ")),
                                        source: action.source,
                                        conflict: false,
                                    })
                                    .collect::<Vec<_>>()
                            } else {
                                s.shortcuts.clone()
                            };
                            let rows = rows
                                .into_iter()
                                .filter(|row| {
                                    let descriptor = if let Some(action) =
                                        ACTIONS.iter().find(|a| a.id == row.action)
                                    {
                                        format!(
                                            "{} {} {} {} {}",
                                            row.title,
                                            row.action,
                                            row.chord.as_deref().unwrap_or(""),
                                            action.category,
                                            action.keywords
                                        )
                                    } else {
                                        format!(
                                            "{} {} {}",
                                            row.title,
                                            row.action,
                                            row.chord.as_deref().unwrap_or("")
                                        )
                                    };
                                    search::matches(&descriptor, &filter)
                                })
                                .collect::<Vec<_>>();
                            (rows, s.capabilities.edit_shortcuts)
                        }))
                    },
                    move |b, view| {
                        let (shortcuts, editable) = &view.0;
                        if shortcuts.is_empty() {
                            return vstack().child(hint("No matching actions."));
                        }
                        vstack().children(
                            shortcuts
                                .iter()
                                .map(|shortcut| shortcut_row(b, &send, shortcut, *editable)),
                        )
                    },
                )),
            ],
        ))
        .child(cx.project(
            |s| (s.scripts.clone(), s.capabilities.reload_scripts),
            |_, (scripts, can_reload), cx| {
                let mut rows = vec![row(
                    "settings-scripts-status",
                    "Startup script",
                    scripts.as_ref().map(|s| s.status.as_str()),
                    protected_request(
                        "settings-scripts-reload",
                        "Check & Reload…",
                        ActionTone::Subtle,
                        cx,
                        SettingsAction::CheckAndReloadScripts,
                    )
                    .disabled(!*can_reload),
                )];
                if let Some(scripts) = scripts {
                    rows.extend(scripts.diagnostics.iter().take(10).cloned().map(hint));
                } else {
                    rows.push(hint("Script validation status is unavailable."));
                }
                card("settings-scripts", "Scripts", rows)
            },
        ))
        .child(cx.project(
            |s| s.profiles.clone(),
            |_, profiles, _| {
                let rows = match profiles.as_deref() {
                    Some([]) => vec![hint("No agent profiles were found.")],
                    Some(profiles) => profiles.iter().cloned().map(hint).collect(),
                    None => vec![hint("Agent profiles are unavailable.")],
                };
                card("settings-agent-profiles", "Agent Profiles", rows)
            },
        ))
}

#[ui]
fn shortcut_row(
    b: &mut BuildCx<'_>,
    cx: &Context,
    shortcut: &ShortcutSettings,
    editable: bool,
) -> El {
    let id = format!("settings-keybinding-{}", shortcut.action);
    let source = match shortcut.source {
        BindingSource::Default => "Default".into(),
        BindingSource::Preset => "Preset".into(),
        BindingSource::UserConfig { line } => format!("User config · line {line}"),
    };
    let detail = if shortcut.conflict {
        format!("{source} · conflicts with another binding")
    } else {
        source
    };
    let chord = shortcut.chord.as_deref().map_or_else(
        || status("Unassigned"),
        |chord| keycap(&format!("{id}-chord"), chord),
    );
    let record = editable.then(|| shortcut_recorder(b, cx, &id, shortcut));
    row(
        &id,
        &shortcut.title,
        Some(&detail),
        hstack()
            .spacing(SPACE_6)
            .align(Align::Center)
            .child((chord, record)),
    )
}

#[ui]
fn shortcut_recorder(
    b: &mut BuildCx<'_>,
    cx: &Context,
    id: &str,
    shortcut: &ShortcutSettings,
) -> El {
    // One focused control captures one chord. The host checks conflicts and
    // reviews and persists any resulting edit.
    let snapshot = cx.snapshot;
    let edit_id = format!("{id}-record");
    let focus = edit_id.clone();
    let title = shortcut.title.clone();
    let action = shortcut.action.clone();
    let cx = cx.clone();
    let listening = b.signal(false);
    octara_kit::button(move |r: &mut ReadCx<'_>| {
        if r.get(listening) {
            "Press a shortcut"
        } else {
            "Record…"
        }
    })
    .label(move |r: &mut ReadCx<'_>| {
        if r.get(listening) {
            "Press a shortcut".to_owned()
        } else {
            format!("Record shortcut for {title}")
        }
    })
    .test_id(edit_id)
    .tooltip("Press a key combination to record. Escape cancels.")
    .on_tap(move |w| {
        w.set_if_changed(listening, true);
        w.focus(&focus);
    })
    .build()
    .on_blur(move |w| {
        w.set_if_changed(listening, false);
    })
    .on_key(move |w, event| {
        if !w.get(listening) {
            return false;
        }
        if event.key == Key::Escape {
            w.set(listening, false);
        } else if let Some(chord) = recorded_chord(event) {
            w.set(listening, false);
            if w.with(snapshot, |s| s.capabilities.edit_shortcuts) {
                cx.send(
                    w,
                    SettingsAction::SetShortcut {
                        action: action.clone(),
                        chord,
                    },
                );
            }
        }
        true
    })
}

fn recorded_chord(event: &KeyEvent) -> Option<String> {
    if event.repeat
        || event.modifiers.is_empty()
        || event.key == Key::Enter
            && event
                .modifiers
                .intersects(Modifiers::META | Modifiers::CTRL)
    {
        return None;
    }
    let chord = Chord {
        key: match event.key {
            Key::Char(ch) => Key::Char(event.code.unwrap_or(ch).to_ascii_lowercase()),
            key => key,
        },
        modifiers: event.modifiers,
        platform_mod: false,
    };
    let value = chord.to_string();
    (value.parse() == Ok(chord)).then_some(value)
}

#[ui]
pub(super) fn memory(b: &mut BuildCx<'_>, cx: &Context) -> El {
    let query = b.signal(String::new());
    let snapshot = cx.snapshot;
    let send = cx.clone();
    section()
        .child(card(
            "settings-memory",
            "Memory",
            [
                hstack()
                    .padding(Edges::xy(SPACE_16, SPACE_8))
                    .child(frameless_search(
                        b,
                        "settings-memory-search",
                        "Search memory",
                        "Search notes",
                        query.into(),
                    )),
                vstack().child(keyed(
                    move |r| {
                        let query = r.get(query);
                        Projected(r.with(snapshot, |s| {
                            s.memory.clone().map(|notes| {
                                let counts = memory_counts(&notes);
                                let hits = notes
                                    .into_iter()
                                    .filter(|note| {
                                        note.archived_at_ms.is_none()
                                            && search::matches(
                                                &format!("{} {}", note.title, note.tags.join(" ")),
                                                &query,
                                            )
                                    })
                                    .collect::<Vec<_>>();
                                (counts, hits)
                            })
                        }))
                    },
                    move |_, result| {
                        let Some((counts, notes)) = &result.0 else {
                            return vstack().child(hint("Memory status is unavailable."));
                        };
                        vstack()
                            .child(
                                hstack()
                                    .wrap(FlexWrap::Wrap)
                                    .spacing(SPACE_6)
                                    .padding(Edges::xy(SPACE_16, SPACE_8))
                                    .children(
                                        ["Global", "Repository", "Workspace"]
                                            .into_iter()
                                            .zip(counts)
                                            .map(|(label, (count, pinned))| {
                                                secondary(format!(
                                                    "{label} · {count} notes, {pinned} pinned"
                                                ))
                                                .padding(Edges::xy(8, 4))
                                                .shape(Shape::Capsule)
                                                .background(ColorToken::Elevated)
                                            }),
                                    ),
                            )
                            .child(notes.is_empty().then(|| hint("No matching notes.")))
                            .children(notes.iter().map(|note| memory_row(&send, note)))
                    },
                )),
                row(
                    "settings-memory-clean",
                    "Clean expired notes",
                    Some("Archive expired notes that were never opened."),
                    protected_request(
                        "settings-memory-clean-request",
                        "Clean Up…",
                        ActionTone::Danger,
                        cx,
                        SettingsAction::CleanMemory,
                    )
                    .disabled(move |r: &mut ReadCx<'_>| {
                        !r.with(snapshot, |s| s.capabilities.clean_memory)
                    }),
                ),
            ],
        ))
        .child(cx.project(
            |s| (s.schedules.clone(), s.capabilities.edit_schedules),
            |b, (schedules, editable), cx| {
                let rows = match schedules.as_deref() {
                    Some([]) => vec![hint("No schedules are configured.")],
                    Some(schedules) => schedules
                        .iter()
                        .map(|view| schedule_row(b, cx, view, *editable))
                        .collect(),
                    None => vec![hint("Schedules are unavailable.")],
                };
                card("settings-schedules", "Schedules", rows)
            },
        ))
}

#[ui]
fn memory_row(cx: &Context, note: &MemorySummary) -> El {
    let row_id = format!("settings-memory-{}-{}", scope_id(note.scope), note.id);
    let scope = note.scope;
    let note_id = note.id.clone();
    let label = scope_label(scope);
    let detail = if note.pinned {
        format!("{label} · Pinned")
    } else {
        label.to_owned()
    };
    vstack()
        .child(row(
            &row_id,
            &note.title,
            Some(&detail),
            request(
                &format!("{row_id}-open"),
                "View",
                ActionTone::Ghost,
                cx,
                SettingsAction::OpenMemory(scope, note_id.clone()),
            )
            .label(format!("View {}", note.title)),
        ))
        .child(cx.project(
            move |s| {
                s.memory_note
                    .as_ref()
                    .filter(|note| note.scope == scope && note.id == note_id)
                    .map(|note| note.body.clone())
            },
            |_, body, _| match body {
                Some(body) => hint(body.clone()).sensitive().test_id("settings-open-note"),
                None => vstack(),
            },
        ))
}

fn memory_counts(notes: &[MemorySummary]) -> [(usize, usize); 3] {
    let mut counts = [(0, 0); 3];
    for note in notes.iter().filter(|note| note.archived_at_ms.is_none()) {
        let index = match note.scope {
            MemoryScope::Global => 0,
            MemoryScope::Repo(_) => 1,
            MemoryScope::Workspace(_) => 2,
        };
        counts[index].0 += 1;
        counts[index].1 += usize::from(note.pinned);
    }
    counts
}

fn scope_id(scope: MemoryScope) -> String {
    match scope {
        MemoryScope::Global => "global".into(),
        MemoryScope::Repo(repo) => format!("repo-{repo}"),
        MemoryScope::Workspace(workspace) => format!("workspace-{workspace}"),
    }
}

fn scope_label(scope: MemoryScope) -> &'static str {
    match scope {
        MemoryScope::Global => "Global",
        MemoryScope::Repo(_) => "Repository",
        MemoryScope::Workspace(_) => "Workspace",
    }
}

#[ui]
fn schedule_row(b: &mut BuildCx<'_>, cx: &Context, view: &ScheduleView, editable: bool) -> El {
    let schedule = &view.schedule;
    let schedule_id = schedule.id;
    let id = format!("settings-schedule-{schedule_id}");
    let available = editable && schedule.source == ScheduleSource::User;
    let snapshot = cx.snapshot;
    let send = cx.clone();
    let enable = b.binding(
        move |r| {
            r.with(snapshot, |s| {
                s.schedules
                    .iter()
                    .flatten()
                    .any(|row| row.schedule.id == schedule_id && row.schedule.enabled)
            })
        },
        move |w, enabled| send.send(w, SettingsAction::SetScheduleEnabled(schedule_id, enabled)),
    );
    let source = match schedule.source {
        ScheduleSource::User => "User schedule",
        ScheduleSource::Script { .. } => "Script schedule",
    };
    let detail = format!("{source} · {} runs", view.runs);
    let actions = hstack().spacing(SPACE_6).align(Align::Center).child((
        toggle_switch(
            &format!("{id}-enabled"),
            &format!("Enable {}", schedule.title),
            enable,
        )
        .disabled(!available),
        request(
            &format!("{id}-run"),
            "Run Now",
            ActionTone::Subtle,
            cx,
            SettingsAction::RunSchedule(schedule_id),
        )
        .label(format!("Run {} now", schedule.title))
        .disabled(!editable || !schedule.enabled),
    ));
    let mut runs = view.recent.clone();
    runs.sort_by_key(|run| std::cmp::Reverse(run.scheduled_ms));
    vstack()
        .child(row(&id, &schedule.title, Some(&detail), actions))
        .child((!runs.is_empty()).then(|| {
            hstack()
                .wrap(FlexWrap::Wrap)
                .spacing(SPACE_6)
                .align(Align::Center)
                .padding(Edges::from(
                    [0, SPACE_16, SPACE_8, SPACE_16].map(|x| Some(Length::Px(x as f32))),
                ))
                .child(secondary("Recent runs"))
                .children(runs.iter().take(10).map(|run| {
                    secondary(run_status(run.status))
                        .padding(Edges::xy(6, 2))
                        .shape(Shape::Capsule)
                        .background(ColorToken::Elevated)
                }))
        }))
}

fn run_status(status: ScheduleRunStatus) -> &'static str {
    match status {
        ScheduleRunStatus::Queued => "Queued",
        ScheduleRunStatus::Running => "Running",
        ScheduleRunStatus::Done => "Done",
        ScheduleRunStatus::Skipped => "Skipped",
        ScheduleRunStatus::Failed => "Failed",
        ScheduleRunStatus::Blocked => "Blocked",
        ScheduleRunStatus::Unknown => "Unknown",
    }
}
