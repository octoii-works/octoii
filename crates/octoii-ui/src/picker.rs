//! One picker for navigation, radar, and the application action registry.

use octara::{model::input::Chord, prelude::*};
use octara_kit::{button, headless::PopoverState, icons::PLUS};
use octoii_client::rpc::BlockPlacement;
use octoii_core::{HostId, ProcInstance, SessionAddr, SessionId, WorkspaceId};

use crate::{
    chrome::Shell,
    design::{
        controls::{ActionTone, action_button, frameless_search, icon_action},
        navigation::{DeckLayout, DeckStatus, pill_row, session_capsule},
        overlays::key_hint,
        surfaces::{FloatingMaterial, floating_panel},
        theme::{GROUPED_RULE, SEGMENT_ACTIVE},
        tokens::{CLAMPED_SCROLL_X, CLAMPED_SCROLL_Y},
    },
    model::{
        Action, BindingSource, Catalog, ChromeMode, NavTarget, Overlay, RadarFilter, RadarStatus,
        SplitAxis, SplitTree, WindowState, search_actions,
    },
};

#[derive(Clone, Debug, Eq, PartialEq)]
enum Target {
    Session(SessionId),
    Proc(SessionAddr, ProcInstance),
    Action(Action),
    Split(BlockPlacement),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Item {
    title: String,
    detail: String,
    target: Target,
    tile: Option<SessionTile>,
    status: Option<DeckStatus>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SessionTile {
    pub(crate) session: SessionId,
    pub(crate) title: String,
    deck: DeckLayout,
    status: Option<DeckStatus>,
    count: Option<u32>,
}

pub(crate) fn session_tiles(catalog: Catalog<'_>, window: &WindowState) -> Vec<SessionTile> {
    let badges = catalog.session_badges();
    catalog
        .sessions
        .iter()
        .map(|row| {
            let layout = window
                .layouts()
                .iter()
                .find(|layout| layout.session == row.id);
            let host = layout.map(|layout| layout.host).or_else(|| {
                catalog
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == row.workspace)
                    .map(|workspace| workspace.host)
            });
            let badge = host
                .and_then(|host| badges.get(&SessionAddr::new(host, row.id)))
                .copied();
            let deck = layout.map_or(DeckLayout::Single, |layout| match &layout.tree {
                SplitTree::Leaf(_) => DeckLayout::Single,
                SplitTree::Split {
                    first,
                    second,
                    axis,
                    ..
                } => {
                    if matches!(
                        (first.as_ref(), second.as_ref()),
                        (SplitTree::Leaf(_), SplitTree::Leaf(_))
                    ) {
                        match axis {
                            SplitAxis::Horizontal => DeckLayout::SideBySide,
                            SplitAxis::Vertical => DeckLayout::Stacked,
                        }
                    } else {
                        DeckLayout::Three
                    }
                }
            });
            let title = layout
                .and_then(|layout| layout.title.as_deref())
                .or_else(|| catalog.session_title(host?, row.id))
                .unwrap_or(&row.title);
            SessionTile {
                session: row.id,
                title: title.to_owned(),
                deck,
                status: badge.and_then(|(status, _)| match status {
                    RadarStatus::Blocked => Some(DeckStatus::Blocked),
                    RadarStatus::Error => Some(DeckStatus::Error),
                    RadarStatus::Working => Some(DeckStatus::Working),
                    RadarStatus::Done => Some(DeckStatus::Done),
                    RadarStatus::Idle => None,
                }),
                count: badge.map(|(_, count)| count),
            }
        })
        .collect()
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
    let tiles: std::collections::BTreeMap<_, _> = session_tiles(catalog, window)
        .into_iter()
        .map(|tile| (tile.session, tile))
        .collect();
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
                            .map_or(Target::Session(session), |instance| {
                                Target::Proc(SessionAddr::new(host.id, item.session), instance)
                            }),
                        NavTarget::Session { session, .. } => Target::Session(session),
                        NavTarget::Proc { host, instance } if !only_sessions => {
                            Target::Proc(SessionAddr::new(host, item.session), instance)
                        }
                        _ => return None,
                    };
                    let status = match item.status {
                        RadarStatus::Blocked => Some(DeckStatus::Blocked),
                        RadarStatus::Error => Some(DeckStatus::Error),
                        RadarStatus::Working => Some(DeckStatus::Working),
                        RadarStatus::Done => Some(DeckStatus::Done),
                        RadarStatus::Idle => None,
                    };
                    Some(Item {
                        title: item.title,
                        detail: item.summary,
                        tile: match target {
                            Target::Session(session) => tiles.get(&session).cloned(),
                            _ => None,
                        },
                        status,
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
                tile: tiles.get(&row.id).cloned(),
                status: None,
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
    let geometry = b.window_geometry();
    root.overlay_target(
        Placement::BELOW.align(Align::Center).gap(8.),
        move |r: &mut ReadCx<'_>| {
            Some(AnchorTarget::Point(point(
                r.get(geometry).size.width / 2.,
                44.,
            )))
        },
        move |r| {
            !r.with(shell.security, Option::is_some)
                && matches!(
                    shell.overlay(r),
                    Some(Overlay::QuickSwitch | Overlay::GoToAnything | Overlay::Palette),
                )
        },
        move |_| {
            vstack()
                .width(480)
                .semantic_role(SemanticRole::Dialog)
                .label("Quick picker")
                .layer(LayerPolicy::modal(), move |w| shell.close_overlay(w))
                .child(keyed(
                    move |r| shell.overlay(r) == Some(Overlay::Palette),
                    move |b, palette| picker(b, shell, *palette),
                ))
        },
    )
}

pub(crate) fn popover(
    shell: Shell,
    b: &mut BuildCx<'_>,
    overlay: Overlay,
    placement: Placement,
    anchor: El,
) -> El {
    let open = b.binding(
        move |r| shell.overlay(r) == Some(overlay) && !r.with(shell.security, Option::is_some),
        move |w, open| {
            if open {
                shell.run(w, Action::AllTabs);
            } else if w.read(|r| shell.overlay(r)) == Some(overlay) {
                shell.close_overlay(w);
            }
        },
    );
    let popup = PopoverState::controlled(open)
        .focus_trap(FocusTrapFeatures::INITIAL_FOCUS | FocusTrapFeatures::RESTORE_FOCUS);
    popup.overlay(popup.button(anchor), placement, None, move |b| {
        popup.panel(picker(b, shell, false))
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
                let target = match meta.id {
                    "pane.split_right" => Target::Split(BlockPlacement::Right),
                    "pane.split_down" => Target::Split(BlockPlacement::Down),
                    id => Target::Action(id.parse::<Action>().ok()?),
                };
                let user: Vec<_> = shortcuts
                    .iter()
                    .filter(|shortcut| target == Target::Action(shortcut.action.clone()))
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
                    target,
                    tile: None,
                    status: None,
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
                    tile: None,
                    status: None,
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
                        tile: None,
                        status: None,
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
    if !query.trim().is_empty() {
        groups.extend(shell.navigation(r, query).into_iter().map(|mut group| {
            group
                .items
                .retain(|item| matches!(item.target, Target::Session(_) | Target::Proc(..)));
            group
        }));
    }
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

#[ui]
fn picker(b: &mut BuildCx<'_>, shell: Shell, palette: bool) -> El {
    picker_keys(b, shell);
    let query = b.binding(
        move |r| r.get(shell.query),
        move |w, query| {
            w.set_if_changed(shell.query, query);
            w.set_if_changed(shell.picker_selection, 0);
        },
    );
    let style = b.read(|r| r.with(shell.appearance, |prefs| prefs.interface_style));
    let body = vstack()
        .test_id("quick-picker")
        .min_width(0)
        .min_height(0)
        .padding(12)
        .spacing(8)
        .child(frameless_search(
            b,
            if palette {
                "palette-search"
            } else {
                "picker-search"
            },
            if palette {
                "Search commands and sessions"
            } else {
                "Search sessions and processes"
            },
            "Search",
            query,
        ))
        .child(show(
            move |r| shell.overlay(r) == Some(Overlay::AllTabs),
            move |_| {
                button("Use sidebar")
                    .ghost()
                    .on_tap(move |w| shell.run(w, Action::LayoutToggle))
            },
        ))
        .child(rows(b, shell, true))
        .child(palette.then(|| {
            hstack()
                .min_height(30)
                .align(Align::Center)
                .wrap(FlexWrap::Wrap)
                .spacing(12)
                .select_none()
                .child(key_hint("palette-rebind-key", "⌘↩", "Change keybinding"))
                .child(key_hint("palette-action-key", "↩", "Action"))
                .child(key_hint("palette-dismiss-key", "Esc", "Dismiss"))
        }));
    floating_panel(
        if palette {
            "command-palette"
        } else {
            "navigation-picker"
        },
        style,
        FloatingMaterial::Thick,
        body,
    )
    .width(480)
    .min_width(0)
}

#[ui]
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
        .padding(Edges::horizontal(4))
        .child(show(
            move |r| shell.radar_sidebar(r) || r.get(shell.sidebar_filter),
            move |b| {
                vstack()
                    .padding(Edges::xy(8, 4))
                    .spacing(6)
                    .child(frameless_search(
                        b,
                        "sidebar-search",
                        "Filter sessions",
                        "Filter",
                        search,
                    ))
                    .child(chips(shell))
            },
        ))
        .child(rows(b, shell, false))
        .child(show(
            move |r| {
                r.with(shell.snapshot, |snapshot| {
                    !snapshot.unavailable && snapshot.sessions.is_empty()
                })
            },
            move |_| {
                action_button(
                    "sidebar-add-folder",
                    "Add folder…",
                    ActionTone::Subtle,
                    move |w| shell.run(w, Action::AddWorkspace),
                )
            },
        ))
}

#[ui]
pub(crate) fn session_strip(b: &mut BuildCx<'_>, shell: Shell) -> El {
    let tabs = b.derive_list(move |r| {
        shell
            .open_session_tiles(r)
            .into_iter()
            .map(|tile| (tile.session, tile))
            .collect::<Vec<_>>()
    });
    hstack()
        .test_id("session-strip")
        .label("Open sessions")
        .scroll(Axis::Horizontal)
        .scroll_policy(CLAMPED_SCROLL_X)
        .min_width(0)
        .max_width(520)
        .align(Align::Center)
        .spacing(4)
        .child(each(tabs, move |_, &session, tile| {
            hstack().child(keyed(
                move |r| TileKey(r.get(tile)),
                move |_, TileKey(tile)| {
                    session_capsule(
                        &format!("session-tab-{session}"),
                        &tile.title,
                        tile.deck,
                        tile.status,
                        move |r: &mut ReadCx<'_>| shell.session_selected(r, session),
                        move |w| shell.choose_session(w, session),
                    )
                },
            ))
        }))
}

#[derive(PartialEq)]
struct TileKey(SessionTile);

impl std::fmt::Display for TileKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session-tile")
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum FilterTab {
    All,
    Active,
    Blocked,
}

impl FilterTab {
    const ALL: [Self; 3] = [Self::All, Self::Active, Self::Blocked];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::Blocked => "Blocked",
        }
    }

    fn active(self, statuses: &std::collections::BTreeSet<RadarStatus>) -> bool {
        match self {
            Self::All => statuses.is_empty(),
            Self::Active => {
                statuses.len() == 3
                    && statuses.contains(&RadarStatus::Working)
                    && statuses.contains(&RadarStatus::Blocked)
                    && statuses.contains(&RadarStatus::Error)
            }
            Self::Blocked => {
                statuses.len() == 2
                    && statuses.contains(&RadarStatus::Blocked)
                    && statuses.contains(&RadarStatus::Error)
            }
        }
    }

    fn apply(self, statuses: &mut std::collections::BTreeSet<RadarStatus>) {
        statuses.clear();
        match self {
            Self::All => {}
            Self::Active => {
                statuses.insert(RadarStatus::Working);
                statuses.insert(RadarStatus::Blocked);
                statuses.insert(RadarStatus::Error);
            }
            Self::Blocked => {
                statuses.insert(RadarStatus::Blocked);
                statuses.insert(RadarStatus::Error);
            }
        }
    }
}

fn chips(shell: Shell) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .padding(2)
        .spacing(2)
        .shape(Shape::Capsule)
        .background(ColorToken::Recessed)
        .children(FilterTab::ALL.map(|tab| {
            hstack()
                .grow(1.)
                .min_width(0)
                .min_height(24)
                .align(Align::Center)
                .distribute(Distribute::Center)
                .shape(Shape::Capsule)
                .semantic_role(SemanticRole::Button)
                .label(tab.label())
                .focusable()
                .select_none()
                .cursor(CursorStyle::PointingHand)
                .animation(Animation::fade(0.12))
                .style_with(move |r, style| {
                    if r.with(shell.filter, |filter| tab.active(&filter.statuses)) {
                        style
                            .background(SEGMENT_ACTIVE)
                            .foreground(ColorToken::Label)
                            .shadow(Shadows::custom([BoxShadow::new(
                                0.0,
                                1.0,
                                Color::BLACK.with_alpha(0.08),
                            )
                            .blur_radius(2.0)]))
                    } else {
                        style
                            .background(Color::TRANSPARENT)
                            .foreground(ColorToken::LabelSecondary)
                    }
                })
                .hover(|s| s.foreground(ColorToken::Label))
                .on_tap(move |w| {
                    let mut filter = w.get(shell.filter);
                    tab.apply(&mut filter.statuses);
                    w.set_if_changed(shell.filter, filter);
                    w.set_if_changed(shell.picker_selection, 0);
                })
                .child(text(tab.label()).font(Font::Caption).decorative())
        }))
}

fn rows(b: &mut BuildCx<'_>, shell: Shell, overlay: bool) -> El {
    let groups = b.memo(move |r| {
        if overlay {
            results(shell, r)
        } else {
            shell.sidebar_groups(r)
        }
    });
    let mut list = vstack()
        .semantic_role(SemanticRole::List)
        .label(if overlay {
            "Results"
        } else {
            "Sessions and processes"
        })
        .min_height(0)
        .scroll(Axis::Vertical)
        .scroll_policy(CLAMPED_SCROLL_Y);
    if overlay {
        list = list.min_height(80).max_height(240);
    } else {
        list = list.grow(1.);
    }
    list.child(
        keyed(
            move |r| {
                let filter_active = !overlay
                    && (shell.radar_sidebar(r)
                        || r.with(shell.filter, |filter| {
                            !filter.query.trim().is_empty() || !filter.statuses.is_empty()
                        }));
                Rows(
                    r.get(groups),
                    !overlay && r.with(shell.appearance, |prefs| prefs.sidebar_width < 196),
                    if overlay {
                        std::collections::BTreeSet::new()
                    } else {
                        r.get(shell.collapsed_workspaces)
                    },
                    if overlay {
                        std::collections::BTreeSet::new()
                    } else {
                        r.get(shell.expanded_sessions)
                    },
                    filter_active,
                )
            },
            move |b,
                  Rows(
                groups,
                hide_counts,
                collapsed_workspaces,
                expanded_sessions,
                filter_active,
            )| {
                let mut index = 0;
                let mut previous_host = None;
                let multiple_hosts = groups
                    .iter()
                    .filter_map(|group| group.host.as_ref().map(|(host, _)| host))
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    > 1;
                let mut tree = vstack().spacing(2);
                for (group_index, group) in groups
                    .iter()
                    .filter(|group| !group.items.is_empty())
                    .enumerate()
                {
                    if let Some((host, label)) = &group.host
                        && multiple_hosts
                        && Some(*host) != previous_host
                    {
                        tree = tree.child(
                            text(label.clone())
                                .font(Font::Caption)
                                .font_weight(Weight::Medium)
                                .foreground(ColorToken::LabelSecondary)
                                .padding(Edges::xy(12, 4))
                                .select_none(),
                        );
                        previous_host = Some(*host);
                    }
                    let collapsed = !overlay
                        && !*filter_active
                        && group
                            .workspace
                            .is_some_and(|workspace| collapsed_workspaces.contains(&workspace));
                    if !group.heading.is_empty() {
                        let urgent_status = collapsed
                            .then(|| {
                                group
                                    .items
                                    .iter()
                                    .filter_map(|item| item.status)
                                    .min_by_key(|status| match status {
                                        DeckStatus::Blocked => 0,
                                        DeckStatus::Error => 1,
                                        DeckStatus::Working => 2,
                                        DeckStatus::Done => 3,
                                    })
                                    .filter(|status| !matches!(status, DeckStatus::Done))
                            })
                            .flatten();
                        tree = tree.child(workspace_header(
                            b,
                            shell,
                            group,
                            overlay,
                            group_index > 0,
                            urgent_status,
                        ));
                    }
                    if collapsed {
                        index += group.items.len();
                        continue;
                    }
                    for item in &group.items {
                        if !overlay
                            && !*filter_active
                            && let Target::Proc(addr, _) = item.target
                            && matches!(item.status, None | Some(DeckStatus::Done))
                            && !expanded_sessions.contains(&addr.session)
                        {
                            index += 1;
                            continue;
                        }
                        let target = item.target.clone();
                        let row = if !overlay && let Some(tile) = &item.tile {
                            let session = tile.session;
                            pill_row(
                                &format!("sidebar-session-{session}"),
                                &tile.title,
                                tile.deck,
                                tile.status,
                                tile.count.filter(|_| !*hide_counts),
                                move |r: &mut ReadCx<'_>| shell.session_selected(r, session),
                                move |w| {
                                    if w.read(|r| shell.session_selected(r, session)) {
                                        w.update(shell.expanded_sessions, |set| {
                                            if !set.remove(&session) {
                                                set.insert(session);
                                            }
                                        });
                                    } else {
                                        activate(shell, w, target.clone());
                                    }
                                },
                            )
                            .description(item.detail.clone())
                        } else {
                            result_row(shell, item, index, overlay)
                        };
                        tree = tree.child(row);
                        index += 1;
                    }
                }
                if index == 0 {
                    tree = tree.child(
                        text("No matches")
                            .font(Font::Subheadline)
                            .foreground(ColorToken::LabelSecondary)
                            .padding(12)
                            .select_none(),
                    );
                }
                tree
            },
        ),
    )
}

#[ui]
fn workspace_header(
    b: &mut BuildCx<'_>,
    shell: Shell,
    group: &Group,
    overlay: bool,
    separated: bool,
    urgent_status: Option<DeckStatus>,
) -> El {
    let hovered = b.signal(false);
    let workspace = group.workspace;
    let heading = text(group.heading.clone())
        .font(Font::Caption)
        .foreground(ColorToken::LabelSecondary)
        .hover(|s| s.foreground(ColorToken::Label))
        .grow(1.)
        .min_width(0)
        .truncate()
        .select_none();
    let heading = if !overlay && let Some(workspace) = workspace {
        heading
            .semantic_role(SemanticRole::Button)
            .label(format!("Toggle {}", group.heading))
            .cursor(CursorStyle::PointingHand)
            .on_tap(move |w| {
                w.update(shell.collapsed_workspaces, |set| {
                    if !set.remove(&workspace) {
                        set.insert(workspace);
                    }
                });
            })
    } else {
        heading
    };
    let urgent_dot = urgent_status.map(|status| {
        let tone = match status {
            DeckStatus::Blocked => ColorToken::Warning,
            DeckStatus::Error => ColorToken::Danger,
            DeckStatus::Working => ColorToken::Accent,
            DeckStatus::Done => ColorToken::Success,
        };
        hstack()
            .size(6)
            .fixed()
            .shape(Shape::Circle)
            .background(tone)
            .decorative()
    });
    let new_session = group
        .host
        .as_ref()
        .zip(group.workspace)
        .filter(|((host, _), _)| !overlay && *host == shell.host())
        .map(|((host, _), workspace)| {
            let host = *host;
            icon_action(
                &format!("workspace-new-session-{workspace}"),
                "New session in workspace",
                PLUS,
                false,
                move |w| shell.new_session_in(w, host, workspace),
            )
            .animation(Animation::fade(0.12))
            .style_with(move |r, style| style.opacity(if r.get(hovered) { 1.0 } else { 0.0 }))
            .focus_visible(|s| s.opacity(1.0))
        });
    hstack()
        .min_height(26)
        .align(Align::Center)
        .spacing(6)
        .padding(Edges {
            left: Some(12.into()),
            right: Some(12.into()),
            top: Some((if separated { 12 } else { 2 }).into()),
            bottom: None,
        })
        .on_hover(move |w, inside| w.set(hovered, inside))
        .child(heading)
        .child(urgent_dot)
        .child(new_session)
}

#[ui]
fn result_row(shell: Shell, item: &Item, index: usize, overlay: bool) -> El {
    let target = item.target.clone();
    let is_sidebar_proc = !overlay && matches!(item.target, Target::Proc(_, _));
    let row = hstack()
        .test_id(format!("picker-result-{index}"))
        .min_height(if is_sidebar_proc { 26 } else { 32 })
        .padding(if is_sidebar_proc {
            Edges {
                left: Some(12.into()),
                right: Some(12.into()),
                top: Some(3.into()),
                bottom: Some(3.into()),
            }
        } else {
            Edges::xy(12, 4)
        })
        .spacing(8)
        .align(Align::Center)
        .shape(Shape::Capsule)
        .min_width(0)
        .semantic_role(SemanticRole::Button)
        .label(item.title.clone())
        .description(item.detail.clone())
        .focusable()
        .select_none()
        .hover(|s| s.background(ColorToken::FillHover))
        .on_tap(move |w| activate(shell, w, target.clone()));
    let row = if overlay {
        row.style_with(move |r, style| {
            if r.get(shell.picker_selection) == index {
                style
                    .background(ColorToken::Accent)
                    .foreground(ColorToken::OnAccent)
            } else {
                style.foreground(ColorToken::Label)
            }
        })
        .on_focus(move |w| {
            w.set_if_changed(shell.picker_selection, index);
        })
        .on_hover(move |w, entered| {
            if entered {
                w.set_if_changed(shell.picker_selection, index);
            }
        })
    } else if !item.detail.is_empty() {
        row.tooltip(item.detail.clone())
    } else {
        row
    };
    let dot = is_sidebar_proc.then(|| {
        let tone = match item.status {
            Some(DeckStatus::Blocked) => ColorToken::Warning,
            Some(DeckStatus::Error) => ColorToken::Danger,
            Some(DeckStatus::Working) => ColorToken::Accent,
            Some(DeckStatus::Done) => ColorToken::Success,
            None => ColorToken::LabelTertiary,
        };
        hstack()
            .size(6)
            .fixed()
            .shape(Shape::Circle)
            .background(tone)
            .decorative()
    });
    let title = if is_sidebar_proc {
        text(item.title.clone())
            .font(Font::Caption)
            .foreground(ColorToken::LabelSecondary)
            .grow(1.)
            .min_width(0)
            .truncate()
    } else {
        text(item.title.clone()).grow(1.).min_width(0).truncate()
    };
    let content = row
        .child(dot)
        .child(title)
        .child((overlay && !item.detail.is_empty()).then(|| {
            text(item.detail.clone())
                .font(Font::Caption)
                .truncate()
                .max_width(156)
        }));
    if is_sidebar_proc {
        hstack()
            .fill_width()
            .min_width(0)
            .padding(Edges {
                left: Some(24.into()),
                right: Some(4.into()),
                top: None,
                bottom: None,
            })
            .spacing(4)
            .align(Align::Stretch)
            .child(
                vstack()
                    .width(hairline())
                    .align_self(AlignItems::Stretch)
                    .fixed()
                    .background(GROUPED_RULE)
                    .decorative(),
            )
            .child(content.grow(1.))
    } else {
        content
    }
}

#[derive(PartialEq)]
struct Rows(
    Vec<Group>,
    bool,
    std::collections::BTreeSet<WorkspaceId>,
    std::collections::BTreeSet<SessionId>,
    bool,
);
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
        Target::Proc(addr, instance) => shell.choose_published_proc(w, addr, instance),
        Target::Action(action) => {
            shell.close_overlay(w);
            shell.run(w, action);
        }
        Target::Split(place) => shell.show_picker(w, place),
    }
}

fn picker_keys(b: &mut BuildCx<'_>, shell: Shell) {
    b.on_chord(
        "mod+enter".parse().expect("valid keybinding chord"),
        move |w| {
            if w.read(|r| shell.overlay(r)) == Some(Overlay::Palette) {
                shell.open_settings(w, crate::settings::SettingsPage::Shortcuts);
            }
        },
    );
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
