use super::*;
use octara::model::input::Chord;
use octara::model::window::WindowChrome;
use octara_kit::icons::{
    BROWSER, CHAT_DOTS, COMMAND, CORNERS_IN, CORNERS_OUT, CROSSHAIR, DOTS_THREE, EYE, FILE_CODE,
    FILE_TEXT, FUNNEL_SIMPLE, GEAR_SIX, GLOBE, PLUS, SIDEBAR_SIMPLE, STACK, TERMINAL, X,
};
use octara_kit::overlay::PopoverState;

use crate::design::{
    controls::{ActionTone, action_button, action_target, icon_action},
    icons::{IconState, PhosphorIcon, icon},
    stream,
    surfaces::{
        FloatingMaterial, GapAxis, PaneAction, PaneChrome, PaneFrame, PaneHeader, floating_panel,
        pane_frame_with, resizable_gap_handle,
    },
    theme::GROUPED_RULE,
    tokens::{
        CLAMPED_SCROLL_Y, ICON_CONTROL, ICON_GLYPH, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH, SPACE_2,
        SPACE_4, SPACE_6, SPACE_8, SPACE_12, SPACE_16, TOOLBAR_HEIGHT, UTILITY_HEIGHT,
    },
};

#[derive(Clone, Copy, PartialEq)]
enum SidebarActions {
    Compact,
    Overflow,
    Expanded,
}

impl std::fmt::Display for SidebarActions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Compact => "compact",
            Self::Overflow => "overflow",
            Self::Expanded => "expanded",
        })
    }
}

impl SidebarActions {
    fn for_width(width: u16) -> Self {
        match width {
            0..=195 => Self::Compact,
            196..=225 => Self::Overflow,
            _ => Self::Expanded,
        }
    }
}

impl Shell {
    #[ui]
    pub(super) fn workspace(self, b: &mut BuildCx<'_>, mount: WindowMount) -> El {
        let chrome = b.window_chrome();
        vstack()
            .test_id("workspace-shell")
            .grow(1.)
            .min_width(0)
            .min_height(0)
            .relative()
            .style_with(move |r, style| {
                if self.toolbar_layout(r) == ToolbarLayout::Below {
                    style.direction(FlexDirection::ColumnReverse)
                } else {
                    style.direction(FlexDirection::Column)
                }
            })
            .child(show(
                move |r| self.chrome(r) == ChromeMode::TopTabs,
                move |_| {
                    keyed(
                        move |r| self.toolbar_layout(r) == ToolbarLayout::Below,
                        move |b, &below| self.toolbar(b, chrome, ToolbarKind::Horizontal { below }),
                    )
                },
            ))
            .child(
                hstack()
                    .grow(1.)
                    .min_width(0)
                    .min_height(0)
                    .style_with(move |r, style| {
                        if self.toolbar_layout(r) == ToolbarLayout::Right {
                            style.direction(FlexDirection::RowReverse)
                        } else {
                            style.direction(FlexDirection::Row)
                        }
                    })
                    .child(self.sidebar(chrome))
                    .child(show(
                        move |r| {
                            matches!(
                                self.chrome(r),
                                ChromeMode::Sidebar {
                                    collapsed: false,
                                    ..
                                }
                            )
                        },
                        move |_| {
                            let direction = move |w: &mut WriteCx<'_>| {
                                if w.read(|r| self.toolbar_layout(r)) == ToolbarLayout::Right {
                                    -1.
                                } else {
                                    1.
                                }
                            };
                            resizable_gap_handle(
                                "sidebar-resize",
                                GapAxis::Vertical,
                                move |w| {
                                    direction(w)
                                        * w.with(self.appearance, |prefs| {
                                            f32::from(prefs.sidebar_width)
                                        })
                                },
                                move |w, position| {
                                    if w.with(self.security, Option::is_some) {
                                        return;
                                    }
                                    let target = (position * direction(w)).clamp(
                                        f32::from(SIDEBAR_MIN_WIDTH),
                                        f32::from(SIDEBAR_MAX_WIDTH),
                                    );
                                    let width = (target / 2.).round() as u16 * 2;
                                    let mut prefs = w.get(self.appearance);
                                    if prefs.sidebar_width != width {
                                        if w.read(|r| self.overlay(r))
                                            == Some(Overlay::ToolbarOverflow)
                                        {
                                            self.close_overlay(w);
                                        }
                                        prefs.sidebar_width = width;
                                        w.set_if_changed(self.appearance, prefs);
                                        w.set_if_changed(self.sidebar_width_changed, Some(width));
                                    }
                                },
                            )
                            .label("Resize sidebar")
                        },
                    ))
                    .child(
                        hstack()
                            .test_id("workspace-canvas")
                            .grow(1.)
                            .min_width(0)
                            .min_height(0)
                            .style_with(move |r, style| {
                                let has_sidebar = matches!(
                                    self.chrome(r),
                                    ChromeMode::Sidebar {
                                        collapsed: false,
                                        ..
                                    }
                                );
                                let layout = self.toolbar_layout(r);
                                style.padding(Edges {
                                    top: Some(SPACE_6.into()),
                                    bottom: Some(SPACE_6.into()),
                                    left: Some(
                                        if has_sidebar && layout == ToolbarLayout::Left {
                                            0
                                        } else {
                                            SPACE_6
                                        }
                                        .into(),
                                    ),
                                    right: Some(
                                        if has_sidebar && layout == ToolbarLayout::Right {
                                            0
                                        } else {
                                            SPACE_6
                                        }
                                        .into(),
                                    ),
                                })
                            })
                            .child(
                                vstack()
                                    .grow(1.)
                                    .min_width(0)
                                    .min_height(0)
                                    .child(self.canvas(mount, chrome)),
                            )
                            .child(self.tool_pane()),
                    ),
            )
            .child(show(
                move |r| {
                    matches!(
                        self.chrome(r),
                        ChromeMode::Sidebar {
                            collapsed: true,
                            ..
                        }
                    )
                },
                move |b| {
                    self.toolbar(b, chrome, ToolbarKind::Collapsed)
                        .absolute()
                        .top(SPACE_6)
                        .style_with(move |r, style| {
                            if self.toolbar_layout(r) == ToolbarLayout::Right {
                                style.right(SPACE_8)
                            } else {
                                style.left(r.get(chrome).leading_inset + SPACE_6 as f32)
                            }
                        })
                },
            ))
            .child(show(
                move |r| matches!(self.chrome(r), ChromeMode::Focus { .. }),
                move |_| self.focus_controls(),
            ))
    }

    pub(crate) fn chrome(self, r: &mut ReadCx<'_>) -> ChromeMode {
        r.with(self.state, |state| state.window.chrome())
    }

    fn toolbar_layout(self, r: &mut ReadCx<'_>) -> ToolbarLayout {
        let desired = r.with(self.appearance, |prefs| prefs.toolbar_layout);
        match (self.chrome(r), desired) {
            (ChromeMode::Sidebar { .. }, ToolbarLayout::Above | ToolbarLayout::Below) => {
                ToolbarLayout::Left
            }
            (ChromeMode::TopTabs, ToolbarLayout::Left | ToolbarLayout::Right) => {
                ToolbarLayout::Above
            }
            _ => desired,
        }
    }

    #[ui]
    fn toolbar(
        self,
        b: &mut BuildCx<'_>,
        chrome: ReadSignal<WindowChrome>,
        kind: ToolbarKind,
    ) -> El {
        let placement = match kind {
            ToolbarKind::Horizontal { below: true } => Placement::ABOVE.fit(true),
            _ => Placement::BELOW,
        };
        let leading = if matches!(kind, ToolbarKind::Horizontal { .. }) {
            picker::popover(
                self,
                b,
                Overlay::AllTabs,
                placement,
                icon_action(
                    "all-sessions",
                    "All sessions",
                    STACK,
                    move |r: &mut ReadCx<'_>| self.overlay(r) == Some(Overlay::AllTabs),
                    |_| {},
                ),
            )
        } else {
            icon_action(
                "sidebar-toggle",
                "Show or hide sidebar · ⌘/",
                SIDEBAR_SIMPLE,
                false,
                move |w| self.run(w, Action::SidebarToggle),
            )
            .width(ICON_CONTROL)
        };
        let bar = hstack()
            .test_id("window-chrome")
            .shrink(0.)
            .align(Align::Center)
            .spacing(SPACE_2);
        if matches!(kind, ToolbarKind::Collapsed) {
            return bar
                .height(28)
                .shape(Shape::Capsule)
                .material(Material::GlassChrome)
                .z_index(2)
                .child(leading)
                .child(self.toolbar_actions(b, placement, SidebarActions::Expanded));
        }
        let bar = bar
            .height(TOOLBAR_HEIGHT)
            .window_drag_region(true)
            .style_with(move |r, style| {
                let chrome = r.get(chrome);
                let layout = self.toolbar_layout(r);
                let leading = if matches!(layout, ToolbarLayout::Above | ToolbarLayout::Left) {
                    chrome.leading_inset
                } else {
                    0.
                };
                let trailing = if layout == ToolbarLayout::Above {
                    chrome.trailing_inset
                } else {
                    0.
                };
                style
                    .padding(Edges {
                        left: Some(
                            (leading + if leading > 0. { SPACE_8 } else { SPACE_6 } as f32).into(),
                        ),
                        right: Some((trailing + SPACE_6 as f32).into()),
                        ..Edges::default()
                    })
                    .min_height(if layout == ToolbarLayout::Below {
                        0.
                    } else {
                        chrome.titlebar_height
                    })
            })
            .child(leading);
        let drag = hstack().grow(1.).fill_height().window_drag_region(true);
        if matches!(kind, ToolbarKind::Horizontal { .. }) {
            bar.child(picker::session_strip(b, self))
                .child(drag.min_width(SPACE_8))
                .child(self.settings_button("toolbar-settings", SettingsPage::General))
                .child(icon_action(
                    "focus-toggle",
                    "Enter focus",
                    CORNERS_OUT,
                    false,
                    move |w| self.run(w, Action::FocusToggle),
                ))
                .child(self.toolbar_actions(b, placement, SidebarActions::Expanded))
        } else {
            bar.child(drag).child(keyed(
                move |r| {
                    r.with(self.appearance, |prefs| {
                        SidebarActions::for_width(prefs.sidebar_width)
                    })
                },
                move |b, &mode| self.toolbar_actions(b, placement, mode),
            ))
        }
    }

    #[ui]
    fn toolbar_actions(
        self,
        b: &mut BuildCx<'_>,
        placement: Placement,
        mode: SidebarActions,
    ) -> El {
        let row = hstack().shrink(0.).align(Align::Center).spacing(SPACE_4);
        let row = if mode == SidebarActions::Expanded {
            row.child(self.activity_anchor(b, placement)).child(
                icon_action(
                    "open-command-palette",
                    "Command palette · ⌘K",
                    COMMAND,
                    move |r: &mut ReadCx<'_>| self.overlay(r) == Some(Overlay::Palette),
                    move |w| self.run(w, Action::Palette),
                )
                .width(ICON_CONTROL),
            )
        } else {
            row.child(self.toolbar_overflow(b, mode == SidebarActions::Compact))
        };
        if mode == SidebarActions::Compact {
            row
        } else {
            row.child(
                icon_action(
                    "new-session",
                    "New session · ⌘T",
                    PLUS,
                    false,
                    move |w| self.run(w, Action::NewTab),
                )
                .width(ICON_CONTROL),
            )
        }
    }

    #[ui]
    fn toolbar_overflow(self, b: &mut BuildCx<'_>, include_new_session: bool) -> El {
        let open = b.binding(
            move |r| {
                matches!(
                    self.overlay(r),
                    Some(Overlay::ToolbarOverflow | Overlay::Radar)
                ) && !r.with(self.security, Option::is_some)
            },
            move |w, open| {
                if w.with(self.security, Option::is_some) {
                    return;
                }
                if open {
                    w.update(self.state, |state| state.window.open_toolbar_overflow());
                } else if w.read(|r| {
                    matches!(
                        self.overlay(r),
                        Some(Overlay::ToolbarOverflow | Overlay::Radar)
                    )
                }) {
                    self.close_overlay(w);
                }
            },
        );
        let anchor = icon_action(
            "toolbar-overflow",
            "More toolbar actions",
            DOTS_THREE,
            open,
            |_| {},
        )
        .width(ICON_CONTROL);
        let popup = PopoverState::controlled(open)
            .focus_trap(FocusTrapFeatures::INITIAL_FOCUS | FocusTrapFeatures::RESTORE_FOCUS);
        popup.overlay(popup.button(anchor), Placement::BELOW, None, move |_| {
            popup.panel(vstack().child(keyed(
                move |r| self.overlay(r) == Some(Overlay::Radar),
                move |b, &activity| {
                    if activity {
                        self.activity_panel(b)
                    } else {
                        self.toolbar_menu(b, include_new_session)
                    }
                },
            )))
        })
    }

    #[ui]
    fn toolbar_menu(self, b: &mut BuildCx<'_>, include_new_session: bool) -> El {
        let theme = b.read(|r| {
            r.with(self.appearance, |prefs| {
                prefs.design_theme(ColorScheme::Light)
            })
        });
        let body = vstack()
            .width(216)
            .padding(SPACE_6)
            .spacing(SPACE_2)
            .child(self.toolbar_menu_item("overflow-activity", "Activity", EYE, Action::Activity))
            .child(self.toolbar_menu_item(
                "overflow-palette",
                "Command Palette",
                COMMAND,
                Action::Palette,
            ));
        let body = if include_new_session {
            body.child(self.toolbar_menu_item(
                "overflow-new-session",
                "New Session",
                PLUS,
                Action::NewTab,
            ))
        } else {
            body
        };
        floating_panel(
            "toolbar-overflow-menu",
            theme,
            FloatingMaterial::Thick,
            body,
        )
    }

    #[ui]
    fn toolbar_menu_item(self, id: &str, label: &str, glyph: PhosphorIcon, action: Action) -> El {
        let row = hstack()
            .height(32)
            .align(Align::Center)
            .spacing(SPACE_8)
            .padding(Edges::horizontal(SPACE_8))
            .shape(Shape::Capsule)
            .hover(|style| style.background(ColorToken::FillHover))
            .child(icon(&format!("{id}-glyph"), glyph, IconState::Idle, 16).decorative())
            .child(text(label.to_owned()).truncate());
        action_target(id, label, row, move |w| {
            if w.with(self.security, Option::is_some) {
                return;
            }
            self.close_overlay(w);
            self.run(w, action.clone());
        })
    }

    fn settings_button(self, id: &str, page: SettingsPage) -> El {
        let (name, glyph) = match page {
            SettingsPage::Daemon => ("Daemon settings", GEAR_SIX),
            SettingsPage::RemoteHosts => ("Remote hosts", GLOBE),
            _ => ("Settings · ⌘,", GEAR_SIX),
        };
        icon_action(id, name, glyph, false, move |w| self.open_settings(w, page))
    }

    #[ui]
    fn sidebar(self, chrome: ReadSignal<WindowChrome>) -> View {
        show(
            move |r| {
                matches!(
                    self.chrome(r),
                    ChromeMode::Sidebar {
                        collapsed: false,
                        ..
                    }
                )
            },
            move |b| {
                vstack()
                    .fill_height()
                    .shrink(0.)
                    .style_with(move |r, style| {
                        style.width(r.with(self.appearance, |prefs| {
                            i32::from(
                                prefs
                                    .sidebar_width
                                    .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH),
                            )
                        }))
                    })
                    .test_id("session-sidebar")
                    .child(self.toolbar(b, chrome, ToolbarKind::Sidebar))
                    .child(picker::navigation(b, self).grow(1.).min_height(0))
                    .child(self.tools_anchor())
                    .child(
                        hstack()
                            .align(Align::Center)
                            .height(UTILITY_HEIGHT)
                            .padding(Edges::horizontal(SPACE_8))
                            .spacing(SPACE_2)
                            .child(icon_action(
                                "sidebar-filter",
                                "Filter sessions",
                                FUNNEL_SIMPLE,
                                move |r: &mut ReadCx<'_>| {
                                    r.get(self.sidebar_filter) || self.radar_sidebar(r)
                                },
                                move |w| {
                                    if w.with(self.security, Option::is_some) {
                                        return;
                                    }
                                    if w.read(|r| self.radar_sidebar(r)) {
                                        self.run(w, Action::RadarToggle);
                                    } else {
                                        w.update(self.sidebar_filter, |open| *open = !*open);
                                    }
                                },
                            ))
                            .child(spacer())
                            .child(self.settings_button("sidebar-daemon", SettingsPage::Daemon))
                            .child(
                                self.settings_button("sidebar-hosts", SettingsPage::RemoteHosts),
                            ),
                    )
            },
        )
    }

    #[ui]
    fn focus_controls(self) -> El {
        hstack()
            .absolute()
            .top(SPACE_8)
            .right(SPACE_8)
            .z_index(2)
            .spacing(SPACE_2)
            .padding(SPACE_2)
            .shape(Shape::Capsule)
            .material(Material::GlassChrome)
            .child(icon_action(
                "focus-follow",
                "Toggle follow",
                CROSSHAIR,
                move |r: &mut ReadCx<'_>| {
                    matches!(self.chrome(r), ChromeMode::Focus { follow: true })
                },
                move |w| {
                    let enabled = !matches!(
                        w.read(|r| self.chrome(r)),
                        ChromeMode::Focus { follow: true }
                    );
                    self.run(w, Action::FocusFollow { enabled });
                },
            ))
            .child(icon_action(
                "focus-toggle",
                "Exit focus",
                CORNERS_IN,
                true,
                move |w| self.run(w, Action::FocusToggle),
            ))
    }

    fn canvas(self, mount: WindowMount, chrome: ReadSignal<WindowChrome>) -> View {
        keyed(
            move |r| {
                r.with(self.state, |state| {
                    let tree = state
                        .window
                        .active_layout()
                        .map(|layout| layout.tree.clone());
                    let blocks = tree
                        .as_ref()
                        .into_iter()
                        .flat_map(SplitTree::panes)
                        .filter_map(|pane| {
                            let block = pane.content.block;
                            state
                                .resolved(&pane.content)
                                .map(|mounted| (block, mounted.clone()))
                        })
                        .collect();
                    CanvasKey { tree, blocks }
                })
            },
            move |b, canvas| -> El {
                if let Some(tree) = &canvas.tree {
                    self.split_tree(b, tree, &canvas.blocks, &mount, chrome, Vec::new())
                } else {
                    vstack()
                        .fill()
                        .align(Align::Center)
                        .distribute(Distribute::Center)
                        .child(text(move |r: &mut ReadCx<'_>| {
                            if r.with(self.snapshot, |snapshot| snapshot.unavailable) {
                                "Session data unavailable"
                            } else if r.with(self.snapshot, |snapshot| snapshot.sessions.is_empty())
                            {
                                "No sessions"
                            } else {
                                "Choose a process"
                            }
                        }))
                        .child(
                            button("Go to process")
                                .on_tap(move |w| self.run(w, Action::GoToAnything)),
                        )
                }
            },
        )
    }

    fn split_tree(
        self,
        b: &mut BuildCx<'_>,
        tree: &SplitTree,
        blocks: &BTreeMap<BlockRef, Arc<MountedBlock>>,
        mount: &WindowMount,
        chrome: ReadSignal<WindowChrome>,
        path: Vec<bool>,
    ) -> El {
        match tree {
            SplitTree::Leaf(pane) => self.pane(
                b,
                pane,
                blocks.get(&pane.content.block).map(AsRef::as_ref),
                mount,
                path.iter().all(|right| !right).then_some(chrome),
                false,
            ),
            SplitTree::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let horizontal = *axis == SplitAxis::Horizontal;
                let geometry = b.signal(None::<LayoutBox>);
                let initial = *ratio;
                let read_path = path.clone();
                let ratio = b.memo(move |r| {
                    r.with(self.state, |state| {
                        state
                            .window
                            .active_layout()
                            .and_then(|layout| layout.tree.ratio_at(&read_path))
                            .unwrap_or(initial)
                    })
                });
                let resize_path = path.clone();
                let id = format!(
                    "pane-gap-{}",
                    path.iter()
                        .map(|right| if *right { 'r' } else { 'l' })
                        .collect::<String>()
                );
                let available = move |w: &mut WriteCx<'_>| {
                    let size = w.get(geometry).map_or(0., |geometry| {
                        if horizontal {
                            geometry.rect.w
                        } else {
                            geometry.rect.h
                        }
                    });
                    let gap = w.with(self.appearance, |prefs| prefs.pane_style.gap()) as f32;
                    (size - gap).max(0.)
                };
                let gap = resizable_gap_handle(
                    &id,
                    if horizontal {
                        GapAxis::Vertical
                    } else {
                        GapAxis::Horizontal
                    },
                    move |w| available(w) * f32::from(w.get(ratio).basis_points()) / 10_000.,
                    move |w, position| {
                        if w.with(self.security, Option::is_some) {
                            return;
                        }
                        let size = available(w);
                        if size <= 0. {
                            return;
                        }
                        let points = position / size * 10_000.;
                        if let Some(ratio) =
                            crate::model::SplitRatio::new(points.round().clamp(500., 9_500.) as u16)
                        {
                            let mut state = w.get(self.state);
                            state.window.resize_active(&resize_path, ratio);
                            w.set_if_changed(self.state, state);
                        }
                    },
                )
                .style_with(move |r, style| {
                    let gap = r.with(self.appearance, |prefs| prefs.pane_style.gap());
                    if horizontal {
                        style.width(gap)
                    } else {
                        style.height(gap)
                    }
                })
                .visible_when(move |r: &mut ReadCx<'_>| {
                    r.with(self.state, |state| state.window.zoomed_pane().is_none())
                });
                let mut left = path.clone();
                left.push(false);
                let mut right = path;
                right.push(true);
                let first_view = self.split_tree(b, first, blocks, mount, chrome, left);
                let second_view = self.split_tree(b, second, blocks, mount, chrome, right);
                let branch = |tree: &SplitTree, view, primary| {
                    let panes: Vec<_> = tree.panes().into_iter().map(|pane| pane.id).collect();
                    vstack()
                        .min_width(0)
                        .min_height(0)
                        .basis(0)
                        .style_with(move |r, style| {
                            if r.with(self.state, |state| state.window.zoomed_pane().is_some()) {
                                return style.grow(1.);
                            }
                            let fraction = f32::from(r.get(ratio).basis_points()) / 10_000.;
                            style.grow(if primary { fraction } else { 1. - fraction })
                        })
                        .visible_when(move |r: &mut ReadCx<'_>| {
                            r.with(self.state, |state| {
                                state
                                    .window
                                    .zoomed_pane()
                                    .is_none_or(|pane| panes.contains(&pane))
                            })
                        })
                        .child(view)
                };
                hstack()
                    .direction(if horizontal {
                        FlexDirection::Row
                    } else {
                        FlexDirection::Column
                    })
                    .grow(1.)
                    .min_height(0)
                    .min_width(0)
                    .observe_geometry(geometry)
                    .child((
                        branch(first, first_view, true),
                        gap,
                        branch(second, second_view, false),
                    ))
            }
        }
    }

    fn pane(
        self,
        b: &mut BuildCx<'_>,
        pane: &Pane,
        mounted: Option<&MountedBlock>,
        mount: &WindowMount,
        window_chrome: Option<ReadSignal<WindowChrome>>,
        peek: bool,
    ) -> El {
        let id = pane.id;
        let key = pane.content.block;
        let data = &pane.content;
        let (glyph, tool) = match data.kind {
            BlockKind::Terminal(_) => (TERMINAL, true),
            BlockKind::Browser(_) => (BROWSER, true),
            BlockKind::Diff(_) => (FILE_TEXT, true),
            BlockKind::Agent(_) => (CHAT_DOTS, false),
            _ => (FILE_TEXT, false),
        };
        let title = data
            .cwd
            .as_deref()
            .filter(|cwd| !cwd.is_empty())
            .and_then(|cwd| cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
            .map_or_else(
                || data.title.clone(),
                |dir| format!("{} · {dir}", data.title),
            );
        let body = vstack()
            .min_width(0)
            .min_height(0)
            .grow(1.)
            .child(surface::render(b, self, data, mounted, mount, peek));
        let body = if let Some(block) = mounted {
            body.test_id(pane_test_id("capture-block", &block.pane))
        } else {
            body
        };
        let mut root = if peek {
            vstack().child(body)
        } else {
            let pop_out = data.clone();
            pane_frame_with(
                b,
                &format!("pane-{id:?}"),
                PaneFrame::new(title, glyph),
                body,
                move |r| {
                    let focused = r.with(self.state, |state| state.window.focused_pane().is_some_and(|pane| pane.id == id));
                    let needs_inset = !matches!(self.chrome(r), ChromeMode::Sidebar { collapsed: false, .. } if self.toolbar_layout(r) == ToolbarLayout::Left)
                        && !matches!(self.chrome(r), ChromeMode::TopTabs if self.toolbar_layout(r) == ToolbarLayout::Above);
                    let leading_inset = window_chrome.filter(|_| needs_inset).map_or(0., |chrome| r.get(chrome).leading_inset);
                    r.with(self.appearance, |prefs| PaneChrome {
                        focused,
                        density: prefs.pane_style,
                        material: prefs.pane_material,
                        header: if tool && prefs.hover_tool_headers { PaneHeader::ShowOnHover } else { PaneHeader::Quiet },
                        style: prefs.interface_style,
                        leading_inset,
                    })
                },
                Some(Box::new(move |w| self.focus_pane(w, id))),
                Some(format!("block-close-{key}")),
                move |w, action| {
                    if w.with(self.security, Option::is_some) { return; }
                    self.focus_pane(w, id);
                    match action {
                        PaneAction::SplitRight => self.show_picker(w, BlockPlacement::Right),
                        PaneAction::SplitDown => self.show_picker(w, BlockPlacement::Down),
                        PaneAction::PopOut => self.pop_out(w, &pop_out),
                        PaneAction::Zoom => self.run(w, Action::Zoom),
                        PaneAction::Close => self.run(w, Action::ClosePane),
                    }
                },
            )
        }
        .min_width(0)
        .min_height(0)
        .grow(1.)
        .clipped();
        if let Some(block) = mounted {
            root = root.test_id(pane_test_id("mounted-block", &block.pane));
        }
        root
    }

    fn pop_out(self, w: &mut WriteCx<'_>, content: &PaneContent) {
        if matches!(
            content.kind,
            BlockKind::Terminal(_) | BlockKind::Browser(_) | BlockKind::Agent(_)
        ) {
            // Keep stateful native surfaces and the Agent composer in their original mount.
            if !w.with(self.state, |state| state.window.zoomed_pane().is_some()) {
                self.run(w, Action::Zoom);
            }
            if !matches!(w.read(|r| self.chrome(r)), ChromeMode::Focus { .. }) {
                self.run(w, Action::FocusToggle);
            }
        } else {
            let mut state = w.get(self.state);
            let Some(layout) = state.window.active_layout() else {
                return;
            };
            if state.resolved(content).is_none() {
                return;
            }
            let host = layout.host;
            self.close_tool_peek(w);
            state.inline_diff = None;
            state.window.set_peek(Some(Peek {
                host,
                content: content.clone(),
            }));
            w.set_if_changed(self.state, state);
        }
    }

    fn focus_pane(self, w: &mut WriteCx<'_>, pane: crate::model::PaneId) {
        if w.with(self.security, Option::is_some) {
            return;
        }
        let mut state = w.get(self.state);
        state.window.focus_local(pane);
        w.set_if_changed(self.state, state);
    }

    pub(super) fn peek_view(self, mount: WindowMount) -> View {
        keyed(
            move |r| {
                r.with(self.state, |state| {
                    let peek = state.window.peek().cloned();
                    let block = peek
                        .as_ref()
                        .and_then(|peek| state.resolved(&peek.content))
                        .cloned();
                    PeekKey {
                        peek,
                        block,
                        inline_diff: state.inline_diff.clone(),
                    }
                })
            },
            move |b, key| -> El {
                if let Some(diff) = &key.inline_diff {
                    let (added, removed) = stream::diff_counts(diff.patch.lines());
                    return vstack()
                        .fill()
                        .min_width(0)
                        .min_height(0)
                        .test_id("peek-content")
                        .child(
                            hstack()
                                .fill_width()
                                .min_width(0)
                                .min_height(44)
                                .padding(Edges::xy(SPACE_16, SPACE_8))
                                .spacing(SPACE_8)
                                .align(Align::Center)
                                .child(
                                    icon("peek-diff-glyph", FILE_CODE, IconState::Idle, ICON_GLYPH)
                                        .foreground(ColorToken::LabelSecondary),
                                )
                                .child(
                                    text(diff.path.to_string())
                                        .font(Font::Subheadline)
                                        .font_weight(Weight::Medium)
                                        .min_width(0)
                                        .grow(1.)
                                        .truncate()
                                        .select_none(),
                                )
                                .child((added > 0 || removed > 0).then(|| {
                                    hstack().fixed().spacing(SPACE_6).select_none().child((
                                        text(format!("+{added}"))
                                            .font(Font::Caption)
                                            .foreground(ColorToken::Success)
                                            .monospaced_digits(true),
                                        text(format!("−{removed}"))
                                            .font(Font::Caption)
                                            .foreground(ColorToken::Danger)
                                            .monospaced_digits(true),
                                    ))
                                }))
                                .child(icon_action(
                                    "peek-close",
                                    "Close Peek",
                                    X,
                                    false,
                                    move |w| self.run(w, Action::Escape),
                                )),
                        )
                        .child(
                            hstack()
                                .fill_width()
                                .height(hairline())
                                .fixed()
                                .background(GROUPED_RULE)
                                .decorative(),
                        )
                        .child(
                            vstack()
                                .grow(1.)
                                .min_width(0)
                                .min_height(0)
                                .scroll(Axis::Vertical)
                                .scroll_policy(CLAMPED_SCROLL_Y)
                                .padding(Edges::xy(SPACE_16, SPACE_12))
                                .child(
                                    vstack()
                                        .fill_width()
                                        .min_width(0)
                                        .padding(SPACE_12)
                                        .shape(Shape::Concentric)
                                        .corner_radius(crate::design::tokens::CARD_RADIUS)
                                        .background(ColorToken::Elevated)
                                        .child(
                                            doc::DocBlock::diff_content(&diff.patch)
                                                .selectable(true),
                                        ),
                                ),
                        );
                }
                let Some(peek) = &key.peek else {
                    return vstack();
                };
                let pane = Pane {
                    id: crate::model::PaneId::peek(),
                    content: peek.content.clone(),
                    scroll: Default::default(),
                };
                let glyph = match peek.content.kind {
                    BlockKind::Terminal(_) => TERMINAL,
                    BlockKind::Browser(_) => BROWSER,
                    BlockKind::Diff(_) => FILE_CODE,
                    BlockKind::Agent(_) => CHAT_DOTS,
                    _ => FILE_TEXT,
                };
                vstack()
                    .fill()
                    .min_width(0)
                    .min_height(0)
                    .test_id("peek-content")
                    .child(
                        hstack()
                            .fill_width()
                            .min_width(0)
                            .min_height(44)
                            .padding(Edges::xy(SPACE_16, SPACE_8))
                            .spacing(SPACE_8)
                            .align(Align::Center)
                            .child(
                                icon("peek-pane-glyph", glyph, IconState::Idle, ICON_GLYPH)
                                    .foreground(ColorToken::LabelSecondary),
                            )
                            .child(
                                text(peek.content.title.clone())
                                    .font(Font::Subheadline)
                                    .font_weight(Weight::Medium)
                                    .min_width(0)
                                    .grow(1.)
                                    .truncate()
                                    .select_none(),
                            )
                            .child(
                                hstack()
                                    .fixed()
                                    .align(Align::Center)
                                    .spacing(SPACE_6)
                                    .child(action_button(
                                        "peek-pin-split",
                                        "Pin in split",
                                        ActionTone::Subtle,
                                        move |w| self.promote(w, true),
                                    ))
                                    .child(action_button(
                                        "peek-open-session",
                                        "Open session",
                                        ActionTone::Ghost,
                                        move |w| self.promote(w, false),
                                    ))
                                    .child(icon_action(
                                        "peek-close",
                                        "Close Peek",
                                        X,
                                        false,
                                        move |w| self.run(w, Action::Escape),
                                    )),
                            ),
                    )
                    .child(
                        hstack()
                            .fill_width()
                            .height(hairline())
                            .fixed()
                            .background(GROUPED_RULE)
                            .decorative(),
                    )
                    .child(self.pane(b, &pane, key.block.as_deref(), &mount, None, true))
            },
        )
    }

    fn promote(self, w: &mut WriteCx<'_>, split: bool) {
        let mut state = w.get(self.state);
        let Some(peek) = state.window.peek().cloned() else {
            return;
        };
        let session = peek.content.block.session_id;
        if matches!(peek.content.kind, BlockKind::Terminal(_))
            && !state.blocks.contains_key(&peek.content.block)
        {
            if let Some(instance) = peek.content.instance {
                w.set(
                    self.intent,
                    Some(Intent::Open {
                        session,
                        target: BlockTarget::Terminal(octoii_core::ProcRef::local(
                            instance.proc_id.to_string(),
                        )),
                        place: if split {
                            BlockPlacement::Right
                        } else {
                            BlockPlacement::Replace
                        },
                    }),
                );
            }
        } else {
            state.window.activate_session(peek.host, session);
            let _ = state.window.mount_resolved(
                peek.host,
                session,
                peek.content,
                split.then_some(SplitAxis::Horizontal),
                true,
            );
        }
        state.window.set_peek(None);
        w.set_if_changed(self.state, state);
    }

    pub(super) fn approval_status(self, b: &mut BuildCx<'_>) -> View {
        let summary = b.memo(move |r| {
            let active = r.with(self.state, |state| state.window.active_session());
            r.with(self.snapshot, |snapshot| {
                let states = snapshot.pending.get(&active?)?;
                let labels = approval::APPROVAL_STATES
                    .into_iter()
                    .filter_map(|state| {
                        let count = states.iter().filter(|&&value| value == state).count();
                        (count > 0)
                            .then(|| format!("{} ({count})", approval::approval_label(state)))
                    })
                    .collect::<Vec<_>>();
                (!labels.is_empty()).then(|| labels.join(" · "))
            })
        });
        show(
            move |r| r.with(summary, Option::is_some),
            move |_| {
                text(move |r: &mut ReadCx<'_>| r.get(summary).unwrap_or_default())
                    .test_id("session-approval-status")
            },
        )
    }

    pub(super) fn citation_actions(self) -> View {
        show(
            move |r| r.with(self.selection, Option::is_some),
            move |_| {
                hstack()
                    .absolute()
                    .bottom(SPACE_16)
                    .left(0)
                    .right(0)
                    .distribute(Distribute::Center)
                    .pointer_events_none()
                    .z_index(3)
                    .child(
                        hstack()
                            .pointer_events(true)
                            .align(Align::Center)
                            .spacing(SPACE_4)
                            .padding(Edges::xy(SPACE_8, SPACE_4))
                            .shape(Shape::Capsule)
                            .material(Material::GlassChrome)
                            .shadow(crate::design::tokens::Z2)
                            .child(
                                button("Cite")
                                    .ghost()
                                    .pill()
                                    .control_size(ControlSize::Small)
                                    .tooltip("Cite selection · ⌘L")
                                    .test_id("cite-selection")
                                    .on_tap(move |w| {
                                        self.cite(w);
                                    }),
                            )
                            .child(
                                vstack()
                                    .width(hairline())
                                    .height(14)
                                    .fixed()
                                    .background(GROUPED_RULE)
                                    .decorative(),
                            )
                            .child(
                                button("Copy")
                                    .ghost()
                                    .pill()
                                    .control_size(ControlSize::Small)
                                    .on_tap(move |w| {
                                        if let Some(draft) = self.selected_draft(w) {
                                            w.request_service(
                                                ServiceRequest::WriteClipboard {
                                                    items: vec![ClipboardItem::Text(draft.excerpt)],
                                                },
                                                |_, _| {},
                                            );
                                        }
                                    }),
                            ),
                    )
            },
        )
    }

    fn cite(self, w: &mut WriteCx<'_>) -> bool {
        if w.with(self.submission, Submission::busy) {
            return false;
        }
        let Some(draft) = self.selected_draft(w) else {
            return false;
        };
        w.set(self.draft, Some(Arc::new(draft)));
        w.set(self.comment, String::new());
        w.set(self.submission, Submission::Idle);
        w.set(self.selection, None);
        true
    }

    pub(super) fn bind_shortcuts(self, b: &mut BuildCx<'_>) {
        for metadata in crate::model::ACTIONS {
            if matches!(
                metadata.id,
                "pane.close" | "picker.escape" | "proc.mode_cycle" | "selection.smart_all"
            ) {
                continue;
            }
            for shortcut in metadata
                .shortcut
                .into_iter()
                .chain(metadata.shortcut_aliases.iter().copied())
            {
                let [keys] = shortcut.sequence else {
                    continue;
                };
                let Some(chord) = chord(keys) else {
                    continue;
                };
                match metadata.id {
                    "pane.split_right" => {
                        b.on_chord(chord, move |w| self.show_picker(w, BlockPlacement::Right))
                    }
                    "pane.split_down" => {
                        b.on_chord(chord, move |w| self.show_picker(w, BlockPlacement::Down))
                    }
                    id => {
                        if let Ok(action) = id.parse::<Action>() {
                            b.on_chord(chord, move |w| self.run(w, action.clone()));
                        }
                    }
                }
            }
        }
        b.on_chord(
            "mod+l".parse::<Chord>().expect("valid citation chord"),
            move |w| {
                if !w.with(self.security, Option::is_some) {
                    self.cite(w);
                }
            },
        );
    }

    pub(super) fn context_shortcuts(self) -> View {
        vstack()
            .child(show(
                move |r| r.with(self.state, |state| state.window.focused_pane().is_some()),
                move |b| {
                    b.on_chord(
                        "mod+w".parse::<Chord>().expect("valid close chord"),
                        move |w| self.run(w, Action::ClosePane),
                    );
                    View::empty()
                },
            ))
            .child(show(
                move |r| {
                    r.with(self.tools, tools::Tools::in_peek)
                        || r.with(self.state, |state| {
                            state.window.zoomed_pane().is_some()
                                || state.peek_open()
                                || state.window.overlay().is_some()
                        })
                },
                move |b| {
                    b.on_chord(
                        "escape".parse::<Chord>().expect("valid dismiss chord"),
                        move |w| self.run(w, Action::Escape),
                    );
                    View::empty()
                },
            ))
            .child(show(
                move |r| r.with(self.state, |state| state.window.peek().is_some()),
                move |b| {
                    b.on_chord(
                        "mod+enter".parse::<Chord>().expect("valid pin chord"),
                        move |w| {
                            if !w.with(self.security, Option::is_some)
                                && w.read(|r| self.overlay(r)).is_none()
                            {
                                self.promote(w, true);
                            }
                        },
                    );
                    View::empty()
                },
            ))
            .into_view()
    }
}

fn chord(glyphs: &str) -> Option<Chord> {
    let key = glyphs.trim_start_matches(['⇧', '⌘']);
    let key = match key {
        "↩" => "enter",
        "Esc" => "escape",
        key => key,
    };
    let mut spec = String::new();
    if glyphs.contains('⌘') {
        spec.push_str("mod+");
    }
    if glyphs.contains('⇧') {
        spec.push_str("shift+");
    }
    spec.push_str(&key.to_ascii_lowercase());
    spec.parse().ok()
}

#[derive(Clone, Copy)]
enum ToolbarKind {
    Horizontal { below: bool },
    Sidebar,
    Collapsed,
}

struct CanvasKey {
    tree: Option<SplitTree>,
    blocks: BTreeMap<BlockRef, Arc<MountedBlock>>,
}
impl PartialEq for CanvasKey {
    fn eq(&self, other: &Self) -> bool {
        fn same_mount(left: &SplitTree, right: &SplitTree) -> bool {
            match (left, right) {
                (SplitTree::Leaf(left), SplitTree::Leaf(right)) => {
                    left.id == right.id && left.content == right.content
                }
                (
                    SplitTree::Split {
                        axis: a,
                        first: x,
                        second: y,
                        ..
                    },
                    SplitTree::Split {
                        axis: b,
                        first: u,
                        second: v,
                        ..
                    },
                ) => a == b && same_mount(x, u) && same_mount(y, v),
                _ => false,
            }
        }
        self.blocks == other.blocks
            && match (&self.tree, &other.tree) {
                (None, None) => true,
                (Some(left), Some(right)) => same_mount(left, right),
                _ => false,
            }
    }
}

impl std::fmt::Display for CanvasKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("canvas")
    }
}

#[derive(PartialEq)]
struct PeekKey {
    inline_diff: Option<InlineDiff>,
    peek: Option<Peek>,
    block: Option<Arc<MountedBlock>>,
}
impl std::fmt::Display for PeekKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("peek")
    }
}
