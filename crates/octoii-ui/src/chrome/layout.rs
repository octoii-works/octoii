use super::*;
use octara::model::input::Chord;
use octara_kit::{Choice, SplitPaneOptions, SplitPaneState, SplitPaneValue, split_pane, tabs};

impl Shell {
    pub(super) fn titlebar(self, b: &mut BuildCx<'_>) -> El {
        let chrome = b.window_chrome();
        let tabs_model = b.derive_list(move |r| {
            let open = r.with(self.state, |state| state.window.open_sessions().to_vec());
            let terminals = r.get(self.terminals);
            r.with(self.snapshot, |snapshot| {
                catalog(snapshot, &terminals, self.host, |catalog| {
                    open.into_iter()
                        .filter_map(|id| {
                            let row = snapshot.sessions.iter().find(|row| row.id == id)?;
                            let host = snapshot
                                .processes
                                .iter()
                                .find(|proc| proc.session_id == id)
                                .map_or(self.host, |proc| proc.host);
                            let title = catalog.session_title(host, id).unwrap_or(&row.title);
                            let attention = snapshot
                                .processes
                                .iter()
                                .filter(|proc| proc.session_id == id)
                                .map(|proc| catalog.status(proc))
                                .find(|status| {
                                    matches!(
                                        status,
                                        crate::model::RadarStatus::Blocked
                                            | crate::model::RadarStatus::Error
                                    )
                                });
                            Some((
                                id,
                                Choice::new(attention.map_or_else(
                                    || title.into(),
                                    |status| format!("{title} · {}", status.label()),
                                )),
                            ))
                        })
                        .collect::<Vec<_>>()
                })
            })
        });
        let selection = b.binding(
            move |r| r.with(self.state, |state| state.window.active_session()),
            move |w, session| {
                if let Some(session) = session {
                    self.choose_session(w, session);
                }
            },
        );
        let all = picker::popover(
            self,
            b,
            Overlay::AllTabs,
            button("All sessions").ghost().build(),
        );
        let radar_count = b.memo(move |r| {
            let terminals = r.get(self.terminals);
            r.with(self.snapshot, |snapshot| {
                catalog(snapshot, &terminals, self.host, |catalog| {
                    let counts = catalog.radar_counts();
                    let attention = counts.blocked + counts.error;
                    if attention == 0 {
                        "Radar".into()
                    } else {
                        format!("Radar ({attention})")
                    }
                })
            })
        });
        let radar = picker::popover(self, b, Overlay::Radar, button(radar_count).ghost().build());
        hstack()
            .test_id("window-chrome")
            .window_drag_region(true)
            .align(Align::Center)
            .style_with(move |r, style| {
                let chrome = r.get(chrome);
                style
                    .padding(Edges {
                        left: Some(chrome.leading_inset.into()),
                        right: Some(chrome.trailing_inset.into()),
                        ..Edges::default()
                    })
                    .min_height(chrome.titlebar_height)
            })
            .child(
                all.visible_when(move |r: &mut ReadCx<'_>| self.chrome(r) == ChromeMode::TopTabs),
            )
            .child(
                button("Sidebar")
                    .ghost()
                    .tooltip("Show or hide sidebar · ⌘/")
                    .on_tap(move |w| self.run(w, Action::SidebarToggle))
                    .build()
                    .visible_when(move |r: &mut ReadCx<'_>| {
                        matches!(self.chrome(r), ChromeMode::Sidebar { .. })
                    }),
            )
            .child(
                hstack()
                    .grow(1.)
                    .min_width(0)
                    .scroll(Axis::Horizontal)
                    .child(tabs(selection, tabs_model).label("Sessions"))
                    .visible_when(move |r: &mut ReadCx<'_>| self.chrome(r) == ChromeMode::TopTabs),
            )
            .child(
                spacer()
                    .visible_when(move |r: &mut ReadCx<'_>| self.chrome(r) != ChromeMode::TopTabs),
            )
            .child(
                radar.visible_when(move |r: &mut ReadCx<'_>| self.chrome(r) == ChromeMode::TopTabs),
            )
            .child(
                button(radar_count)
                    .ghost()
                    .tooltip("Filter sidebar · ⌘.")
                    .on_tap(move |w| self.run(w, Action::RadarToggle))
                    .build()
                    .visible_when(move |r: &mut ReadCx<'_>| {
                        matches!(self.chrome(r), ChromeMode::Sidebar { .. })
                    }),
            )
            .child(
                button("Commands")
                    .ghost()
                    .tooltip("Command palette · ⇧⌘P")
                    .on_tap(move |w| self.run(w, Action::Palette))
                    .build()
                    .visible_when(move |r: &mut ReadCx<'_>| {
                        !matches!(self.chrome(r), ChromeMode::Focus { .. })
                    }),
            )
            .child(
                button("+")
                    .label("New session")
                    .tooltip("New session · ⌘T")
                    .ghost()
                    .on_tap(move |w| self.run(w, Action::NewTab))
                    .build()
                    .visible_when(move |r: &mut ReadCx<'_>| {
                        !matches!(self.chrome(r), ChromeMode::Focus { .. })
                    }),
            )
            .child(
                button(move |r: &mut ReadCx<'_>| {
                    if matches!(self.chrome(r), ChromeMode::Focus { follow: true }) {
                        "Stop following"
                    } else {
                        "Follow"
                    }
                })
                .ghost()
                .on_tap(move |w| {
                    let enabled = !matches!(
                        w.read(|r| self.chrome(r)),
                        ChromeMode::Focus { follow: true }
                    );
                    self.run(w, Action::FocusFollow { enabled });
                })
                .build()
                .visible_when(move |r: &mut ReadCx<'_>| {
                    matches!(self.chrome(r), ChromeMode::Focus { .. })
                }),
            )
            .child(
                button(move |r: &mut ReadCx<'_>| {
                    if matches!(self.chrome(r), ChromeMode::Focus { .. }) {
                        "Exit focus"
                    } else {
                        "Focus"
                    }
                })
                .test_id("focus-toggle")
                .ghost()
                .on_tap(move |w| self.run(w, Action::FocusToggle)),
            )
    }

    fn chrome(self, r: &mut ReadCx<'_>) -> ChromeMode {
        r.with(self.state, |state| state.window.chrome())
    }

    pub(super) fn sidebar(self) -> View {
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
                picker::navigation(b, self)
                    .fill_height()
                    .width(240)
                    .test_id("session-sidebar")
            },
        )
    }

    pub(super) fn canvas(self, mount: WindowMount) -> View {
        keyed(
            move |r| {
                r.with(self.state, |state| {
                    let tree = state.window.active_layout().map(|layout| {
                        state
                            .window
                            .zoomed_pane()
                            .and_then(|id| layout.tree.pane(id))
                            .map_or_else(
                                || layout.tree.clone(),
                                |pane| SplitTree::Leaf(pane.clone()),
                            )
                    });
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
                    self.split_tree(b, tree, &canvas.blocks, &mount, Vec::new())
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
        path: Vec<bool>,
    ) -> El {
        match tree {
            SplitTree::Leaf(pane) => self.pane(
                b,
                pane,
                blocks.get(&pane.content.block).map(AsRef::as_ref),
                mount,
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
                let length = move |layout: LayoutBox| {
                    if horizontal {
                        layout.rect.w
                    } else {
                        layout.rect.h
                    }
                };
                let read_path = path.clone();
                let write_path = path.clone();
                let initial = *ratio;
                let position = b.binding(
                    move |r| {
                        let size = r.get(geometry).map_or(0., length);
                        let ratio = r.with(self.state, |state| {
                            state
                                .window
                                .active_layout()
                                .and_then(|layout| layout.tree.ratio_at(&read_path))
                                .unwrap_or(initial)
                        });
                        SplitPaneValue::new(size * f32::from(ratio.basis_points()) / 10_000.)
                    },
                    move |w, value: SplitPaneValue| {
                        let length = w.get(geometry).map_or(0., length);
                        if length > 0. && value.primary_size.is_finite() {
                            let points =
                                (value.primary_size / length * 10_000.).clamp(500., 9_500.) as u16;
                            if let Some(ratio) = crate::model::SplitRatio::new(points) {
                                let mut state = w.get(self.state);
                                state.window.resize_active(&write_path, ratio);
                                w.set_if_changed(self.state, state);
                            }
                        }
                    },
                );
                let splitter = SplitPaneState::new(
                    b,
                    position,
                    SplitPaneOptions {
                        axis: if horizontal {
                            Orientation::Horizontal
                        } else {
                            Orientation::Vertical
                        },
                        ..SplitPaneOptions::default()
                    },
                );
                let mut left = path.clone();
                left.push(false);
                let mut right = path;
                right.push(true);
                let first = self.split_tree(b, first, blocks, mount, left);
                let second = self.split_tree(b, second, blocks, mount, right);
                split_pane(splitter)
                    .collapse_buttons(false)
                    .fill()
                    .min_height(0)
                    .min_width(0)
                    .primary(first)
                    .secondary(second)
                    .build(b)
                    .observe_geometry(geometry)
            }
        }
    }

    fn pane(
        self,
        b: &mut BuildCx<'_>,
        pane: &Pane,
        mounted: Option<&MountedBlock>,
        mount: &WindowMount,
        peek: bool,
    ) -> El {
        let id = pane.id;
        let key = pane.content.block;
        let data = &pane.content;
        let icon = match data.kind {
            BlockKind::Terminal(_) => "Terminal",
            BlockKind::Agent(_) => "Agent",
            _ => "Block",
        };
        let title = data
            .cwd
            .as_deref()
            .filter(|cwd| !cwd.is_empty())
            .and_then(|cwd| cwd.trim_end_matches('/').rsplit('/').next())
            .map_or_else(
                || data.title.clone(),
                |dir| format!("{} · {dir}", data.title),
            );
        let mut root = vstack()
            .min_width(0)
            .min_height(0)
            .basis(0)
            .grow(1.)
            .clipped();
        if let Some(block) = mounted {
            root = root.test_id(pane_test_id("mounted-block", &block.pane));
        }
        if !peek {
            root = root
                .child(
                    hstack()
                        .align(Align::Center)
                        .child(
                            button(format!("{icon} · {title}"))
                                .ghost()
                                .on_tap(move |w| {
                                    let mut state = w.get(self.state);
                                    state.window.focus_local(id);
                                    w.set_if_changed(self.state, state);
                                }),
                        )
                        .child(spacer())
                        .child(
                            button("Split right")
                                .ghost()
                                .tooltip("Split right · ⌘D")
                                .on_tap(move |w| {
                                    self.focus_pane(w, id);
                                    self.show_picker(w, BlockPlacement::Right);
                                }),
                        )
                        .child(
                            button("Split down")
                                .ghost()
                                .tooltip("Split down · ⇧⌘D")
                                .on_tap(move |w| {
                                    self.focus_pane(w, id);
                                    self.show_picker(w, BlockPlacement::Down);
                                }),
                        )
                        .child(
                            button("Zoom")
                                .ghost()
                                .tooltip("Zoom pane · ⇧⌘↩")
                                .on_tap(move |w| {
                                    self.focus_pane(w, id);
                                    self.run(w, Action::Zoom);
                                }),
                        )
                        .child(
                            button("Close")
                                .ghost()
                                .tooltip("Close pane · ⌘W")
                                .test_id(format!("block-close-{key}"))
                                .on_tap(move |w| {
                                    self.focus_pane(w, id);
                                    self.run(w, Action::ClosePane);
                                }),
                        ),
                )
                .child(divider());
        }
        root.child(surface::render(b, self, data, mounted, mount, peek))
    }

    fn focus_pane(self, w: &mut WriteCx<'_>, pane: crate::model::PaneId) {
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
                    return vstack()
                        .fill()
                        .min_height(0)
                        .scroll(Axis::Vertical)
                        .test_id("peek-content")
                        .child(text(diff.path.to_string()))
                        .child(doc::DocBlock::diff_content(&diff.patch).selectable(true));
                }
                let Some(peek) = &key.peek else {
                    return vstack();
                };
                let pane = Pane {
                    id: crate::model::PaneId::peek(),
                    content: peek.content.clone(),
                    scroll: Default::default(),
                };
                vstack()
                    .fill()
                    .min_height(0)
                    .test_id("peek-content")
                    .child(
                        hstack()
                            .child(button("Pin in split").on_tap(move |w| self.promote(w, true)))
                            .child(
                                button("Open session")
                                    .ghost()
                                    .on_tap(move |w| self.promote(w, false)),
                            ),
                    )
                    .child(self.pane(b, &pane, key.block.as_deref(), &mount, true))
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
                    .align(Align::Center)
                    .child(spacer())
                    .child(
                        button("Cite")
                            .tooltip("Cite selection · ⌘L")
                            .test_id("cite-selection")
                            .on_tap(move |w| {
                                self.cite(w);
                            }),
                    )
                    .child(button("Copy").ghost().on_tap(move |w| {
                        if let Some(draft) = self.selected_draft(w) {
                            w.request_service(
                                ServiceRequest::WriteClipboard {
                                    items: vec![ClipboardItem::Text(draft.excerpt)],
                                },
                                |_, _| {},
                            );
                        }
                    }))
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
            let Some(shortcut) = metadata.shortcut else {
                continue;
            };
            let [keys] = shortcut.sequence else {
                continue;
            };
            if matches!(
                metadata.id,
                "pane.close" | "picker.escape" | "proc.mode_cycle" | "selection.smart_all"
            ) {
                continue;
            }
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
                    r.with(self.state, |state| {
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

pub(super) fn proc_status(state: &octoii_core::ProcState) -> crate::model::RadarStatus {
    use crate::model::RadarStatus;
    use octoii_core::ProcState;
    match state {
        ProcState::Starting | ProcState::Running => RadarStatus::Working,
        ProcState::Blocked { .. } | ProcState::NeedsHandoff { .. } => RadarStatus::Blocked,
        ProcState::Exited { code: Some(0) } => RadarStatus::Done,
        ProcState::Idle => RadarStatus::Idle,
        _ => RadarStatus::Error,
    }
}
