//! One picker for navigation, radar, and the application action registry.

use octara::{model::input::Chord, prelude::*};
use octara_kit::{OverlayExt, button, list, list_item, text_field};
use octoii_core::{HostId, ProcInstance, SessionId, WorkspaceId};

use crate::{
    chrome::Shell,
    model::{
        Action, BindingSource, Catalog, ChromeMode, NavTarget, Overlay, RadarFilter, RadarStatus,
        WindowState, search_actions,
    },
};

#[derive(Clone, Debug, Eq, PartialEq)]
enum Target {
    Session(SessionId),
    Proc(ProcInstance),
    Action(Action),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Item {
    title: String,
    detail: String,
    target: Target,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Group {
    host: Option<(HostId, String)>,
    workspace: Option<WorkspaceId>,
    heading: String,
    items: Vec<Item>,
}

impl std::fmt::Display for Group {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.heading)
    }
}

pub(crate) fn groups(
    catalog: Catalog<'_>,
    window: &WindowState,
    filter: &RadarFilter,
) -> Vec<Group> {
    let overlay = window.overlay();
    let only_sessions = matches!(overlay, Some(Overlay::QuickSwitch | Overlay::AllTabs));
    let radar = overlay == Some(Overlay::Radar)
        || matches!(
            window.chrome(),
            ChromeMode::Sidebar {
                radar_only: true,
                ..
            }
        );
    let query = filter.query.to_lowercase();
    let mut groups = Vec::new();
    for host in window.navigation(catalog, filter) {
        for workspace in host.workspaces {
            let items = workspace
                .items
                .into_iter()
                .filter_map(|item| {
                    let target = match item.target {
                        NavTarget::Session { session, pane } if radar => window
                            .layouts()
                            .iter()
                            .find(|layout| layout.session == session)
                            .and_then(|layout| layout.tree.pane(pane))
                            .and_then(|pane| pane.content.instance)
                            .map_or(Target::Session(session), Target::Proc),
                        NavTarget::Session { session, .. } => Target::Session(session),
                        NavTarget::Proc { instance, .. } if !only_sessions => {
                            Target::Proc(instance)
                        }
                        _ => return None,
                    };
                    Some(Item {
                        title: item.title,
                        detail: item.summary,
                        target,
                    })
                })
                .collect::<Vec<_>>();
            if !items.is_empty() {
                groups.push(Group {
                    host: Some((host.id, host.title.into())),
                    workspace: Some(workspace.id),
                    heading: workspace.title.into(),
                    items,
                });
            }
        }
    }
    // Closed and empty Sessions still belong to the same grouped directory tree.
    if !radar {
        for row in catalog.sessions {
            if groups.iter().any(|group| {
                group
                    .items
                    .iter()
                    .any(|item| item.target == Target::Session(row.id))
            }) {
                continue;
            }
            let Some(workspace) = catalog
                .workspaces
                .iter()
                .find(|workspace| workspace.id == row.workspace)
            else {
                continue;
            };
            let host = catalog
                .hosts
                .iter()
                .find(|(id, _)| *id == workspace.host)
                .map_or("", |(_, label)| *label);
            let title = catalog
                .session_title(workspace.host, row.id)
                .unwrap_or(&row.title);
            if !query.split_whitespace().all(|word| {
                format!("{host} {} {title}", workspace.title)
                    .to_lowercase()
                    .contains(word)
            }) {
                continue;
            }
            let heading = workspace.title.to_owned();
            let item = Item {
                title: title.into(),
                detail: String::new(),
                target: Target::Session(row.id),
            };
            if let Some(group) = groups.iter_mut().find(|group| {
                group.workspace == Some(workspace.id)
                    && group
                        .host
                        .as_ref()
                        .is_some_and(|(id, _)| *id == workspace.host)
            }) {
                group.items.insert(0, item);
            } else {
                groups.push(Group {
                    host: Some((workspace.host, host.into())),
                    workspace: Some(workspace.id),
                    heading,
                    items: vec![item],
                });
            }
        }
    }
    groups.sort_by_key(|group| (group.host.as_ref().map(|(id, _)| *id), group.workspace));
    groups
}

pub(crate) fn attach(root: El, b: &mut BuildCx<'_>, shell: Shell) -> El {
    let open = b.binding(
        move |r| {
            matches!(
                shell.overlay(r),
                Some(Overlay::QuickSwitch | Overlay::GoToAnything | Overlay::Palette)
            )
        },
        move |w, open| {
            if !open {
                shell.close_overlay(w);
            }
        },
    );
    root.sheet(open, move |sheet| {
        sheet
            .title("Quick picker")
            .content(move |b| picker(b, shell))
    })
}

pub(crate) fn popover(shell: Shell, b: &mut BuildCx<'_>, overlay: Overlay, anchor: El) -> El {
    let open = b.binding(
        move |r| shell.overlay(r) == Some(overlay),
        move |w, open| {
            if open {
                shell.run(
                    w,
                    if overlay == Overlay::AllTabs {
                        Action::AllTabs
                    } else {
                        Action::RadarToggle
                    },
                );
            } else if w.read(|r| shell.overlay(r)) == Some(overlay) {
                shell.close_overlay(w);
            }
        },
    );
    anchor.popover(open, move |popover| {
        popover.content(move |b| picker(b, shell))
    })
}

fn results(shell: Shell, r: &mut ReadCx<'_>) -> Vec<Group> {
    let query = r.get(shell.query);
    if shell.overlay(r) != Some(Overlay::Palette) {
        return shell.navigation(r, query);
    }
    let items = r.with(shell.script_shortcuts, |shortcuts| {
        search_actions(&query)
            .into_iter()
            .filter_map(|meta| {
                let action = meta.id.parse::<Action>().ok()?;
                let user: Vec<_> = shortcuts
                    .iter()
                    .filter(|shortcut| shortcut.action == action)
                    .filter_map(|shortcut| match shortcut.metadata().source {
                        BindingSource::UserConfig { line } => {
                            Some(format!("{} · Script line {line}", shortcut.chord))
                        }
                        _ => None,
                    })
                    .collect();
                Some(Item {
                    title: meta.title.into(),
                    detail: if user.is_empty() {
                        meta.shortcut
                            .map_or_else(String::new, |key| key.sequence.join(" "))
                    } else {
                        user.join(" · ")
                    },
                    target: Target::Action(action),
                })
            })
            .collect()
    });
    let mut groups = vec![Group {
        host: None,
        workspace: None,
        heading: String::new(),
        items,
    }];
    let query = query.to_lowercase();
    let evidence: Vec<_> = shell
        .browser_evidence_palette(r)
        .into_iter()
        .filter_map(|evidence| {
            let address = crate::chrome::browser_target_label(&evidence.target);
            let title = format!("Open in browser · {}", evidence.artifact.title);
            let search =
                format!("{title} {address} {} handoff", evidence.artifact.block).to_lowercase();
            query
                .split_whitespace()
                .all(|term| search.contains(term))
                .then_some(Item {
                    title,
                    detail: address,
                    target: Target::Action(Action::OpenBrowserEvidence {
                        block: evidence.artifact.block,
                    }),
                })
        })
        .collect();
    if !evidence.is_empty() {
        groups.push(Group {
            host: None,
            workspace: None,
            heading: "Browser evidence".into(),
            items: evidence,
        });
    }
    groups.extend(r.with(shell.script_pickers, |pickers| {
        pickers
            .iter()
            .filter_map(|picker| {
                let items: Vec<_> = picker
                    .items
                    .iter()
                    .filter(|item| {
                        let label = format!(
                            "{} {} {} {}",
                            picker.id,
                            picker.title,
                            item.label,
                            item.action.id()
                        )
                        .to_lowercase();
                        query.split_whitespace().all(|word| label.contains(word))
                    })
                    .map(|item| Item {
                        title: item.label.clone(),
                        detail: format!("Script · line {}", picker.line),
                        target: Target::Action(item.action.clone()),
                    })
                    .collect();
                (!items.is_empty()).then(|| Group {
                    host: None,
                    workspace: None,
                    heading: picker.title.clone(),
                    items,
                })
            })
            .collect::<Vec<_>>()
    }));
    groups
}

#[cfg(test)]
#[test]
fn approved_shortcut_uses_one_palette_row_with_its_user_line_and_chord() {
    use crate::chrome::{ConfiguredShortcut, WindowMount, dispatch_action, set_script_shortcuts};

    let mount = WindowMount::default();
    let mut driver = octara_inspect::HeadlessDriver::default();
    let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
    let shell = mount.get(window).unwrap();
    let configured = ConfiguredShortcut {
        action: Action::OpenSchedules,
        chord: "mod+shift+y".into(),
        line: 12,
    };
    assert_eq!(
        configured.metadata().source,
        BindingSource::UserConfig { line: 12 }
    );
    driver
        .app_mut()
        .update_window(window, |w| {
            set_script_shortcuts(&mount, w, window, vec![configured]);
            dispatch_action(&mount, w, window, Action::Palette);
            let hits = w
                .read(|r| results(shell, r))
                .into_iter()
                .flat_map(|group| group.items)
                .filter(|item| item.target == Target::Action(Action::OpenSchedules))
                .collect::<Vec<_>>();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].detail, "mod+shift+y · Script line 12");
        })
        .unwrap();
}

fn picker(b: &mut BuildCx<'_>, shell: Shell) -> El {
    picker_keys(b, shell);
    let query = b.binding(
        move |r| r.get(shell.query),
        move |w, query| {
            w.set_if_changed(shell.query, query);
            w.set_if_changed(shell.picker_selection, 0);
        },
    );
    vstack()
        .test_id("quick-picker")
        .min_width(0)
        .min_height(0)
        .child(
            text_field(query)
                .label("Search")
                .placeholder("Search")
                .autofocus(),
        )
        .child(show(
            move |r| shell.overlay(r) == Some(Overlay::AllTabs),
            move |_| {
                button("Use sidebar")
                    .ghost()
                    .on_tap(move |w| shell.run(w, Action::LayoutToggle))
            },
        ))
        .child(show(
            move |r| shell.overlay(r) == Some(Overlay::Radar),
            move |_| chips(shell),
        ))
        .child(rows(b, shell, true))
}

pub(crate) fn navigation(b: &mut BuildCx<'_>, shell: Shell) -> El {
    let search = b.binding(
        move |r| r.with(shell.filter, |filter| filter.query.clone()),
        move |w, query| {
            let mut filter = w.get(shell.filter);
            filter.query = query;
            w.set_if_changed(shell.filter, filter);
        },
    );
    vstack()
        .min_height(0)
        .child(show(
            move |r| shell.radar_sidebar(r),
            move |_| {
                vstack()
                    .child(
                        text_field(search)
                            .label("Filter radar")
                            .placeholder("Filter radar"),
                    )
                    .child(chips(shell))
            },
        ))
        .child(rows(b, shell, false))
}

fn chips(shell: Shell) -> El {
    hstack().scroll(Axis::Horizontal).children(
        [
            RadarStatus::Blocked,
            RadarStatus::Error,
            RadarStatus::Working,
            RadarStatus::Done,
        ]
        .map(|status| {
            button(move |r: &mut ReadCx<'_>| {
                if r.with(shell.filter, |filter| filter.statuses.contains(&status)) {
                    format!("✓ {}", status.label())
                } else {
                    status.label().to_owned()
                }
            })
            .ghost()
            .on_tap(move |w| {
                let mut filter = w.get(shell.filter);
                if !filter.statuses.remove(&status) {
                    filter.statuses.insert(status);
                }
                w.set_if_changed(shell.filter, filter);
                w.set_if_changed(shell.picker_selection, 0);
            })
        }),
    )
}

fn rows(b: &mut BuildCx<'_>, shell: Shell, overlay: bool) -> El {
    let groups = b.memo(move |r| {
        if overlay {
            results(shell, r)
        } else {
            {
                let query = if shell.radar_sidebar(r) {
                    r.with(shell.filter, |filter| filter.query.clone())
                } else {
                    String::new()
                };
                shell.navigation(r, query)
            }
        }
    });
    list()
        .label(if overlay {
            "Results"
        } else {
            "Sessions and processes"
        })
        .grow(1.)
        .min_height(0)
        .scroll(Axis::Vertical)
        .empty(bind(move |r: &mut ReadCx<'_>| {
            r.with(groups, |groups| {
                groups.iter().all(|group| group.items.is_empty())
            })
        }))
        .empty_view(text("No matches"))
        .child(keyed(
            move |r| Rows(r.get(groups)),
            move |b, rows| {
                let mut index = 0;
                let mut tree = vstack();
                let mut previous_host = None;
                for group in &rows.0 {
                    if let Some((host, label)) = &group.host
                        && Some(*host) != previous_host
                    {
                        tree = tree.child(text(label.clone()).level(2));
                        previous_host = Some(*host);
                    }
                    if !group.heading.is_empty() {
                        tree = tree.child(text(group.heading.clone()).font(Font::Subheadline));
                    }
                    for item in &group.items {
                        let target = item.target.clone();
                        let row_index = index;
                        tree = tree.child(
                            list_item(vstack().child(text(item.title.clone()).truncate()).child(
                                (!item.detail.is_empty()).then(|| {
                                    text(item.detail.clone()).font(Font::Caption).truncate()
                                }),
                            ))
                            .selected(bind(move |r: &mut ReadCx<'_>| {
                                overlay && r.get(shell.picker_selection) == row_index
                            }))
                            .on_tap(move |w| activate(shell, w, target.clone()))
                            .build(b),
                        );
                        index += 1;
                    }
                }
                tree
            },
        ))
        .build(b)
}

#[derive(PartialEq)]
struct Rows(Vec<Group>);
impl std::fmt::Display for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("picker-results")
    }
}

fn activate(shell: Shell, w: &mut WriteCx<'_>, target: Target) {
    if w.with(shell.security, Option::is_some) {
        return;
    }
    match target {
        Target::Session(session) => shell.choose_session(w, session),
        Target::Proc(instance) => {
            if let Some(proc) = w.with(shell.snapshot, |data| {
                data.processes
                    .iter()
                    .find(|proc| proc.instance() == instance)
                    .cloned()
            }) {
                shell.choose_proc(w, &proc);
            }
        }
        Target::Action(action) => {
            shell.close_overlay(w);
            shell.run(w, action);
        }
    }
}

fn picker_keys(b: &mut BuildCx<'_>, shell: Shell) {
    for (chord, next) in [("down", true), ("up", false)] {
        b.on_chord(
            chord.parse::<Chord>().expect("valid navigation chord"),
            move |w| {
                let count = w.read(|r| {
                    results(shell, r)
                        .iter()
                        .map(|group| group.items.len())
                        .sum::<usize>()
                });
                let index = w.get(shell.picker_selection).min(count.saturating_sub(1));
                let next = if next {
                    (index + 1).min(count.saturating_sub(1))
                } else {
                    index.saturating_sub(1)
                };
                w.set_if_changed(shell.picker_selection, next);
            },
        );
    }
    b.on_chord(
        "enter".parse::<Chord>().expect("valid picker chord"),
        move |w| {
            let index = w.get(shell.picker_selection);
            if let Some(item) = w.read(|r| {
                results(shell, r)
                    .into_iter()
                    .flat_map(|group| group.items)
                    .nth(index)
            }) {
                activate(shell, w, item.target);
            }
        },
    );
}
