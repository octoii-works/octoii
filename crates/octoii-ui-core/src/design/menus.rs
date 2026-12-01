//! Domain 3 & 4 (Pickers, Menus & Command Palette): `ChoiceMenu<K>`, `ActionMenu`, `CommandPaletteFrame`.

use std::{fmt::Display, hash::Hash, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    CommandPaletteState, DialogState, PopoverState, PopupOptions, command_palette, dialog,
    headless::SelectionModel, popover,
};

use crate::design::{
    inputs::FramelessInput, keyed_by, motion::haptic, primitives::PillRow,
    surfaces::FloatingSurface,
};

/// Threshold above which `ChoiceMenu<K>` automatically shows a frameless filter input.
pub const CHOICE_MENU_SEARCH_THRESHOLD: usize = 6;

/// One option inside `ChoiceMenu<K>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceItem<K> {
    pub key: K,
    pub label: String,
    pub detail: Option<String>,
    pub group: Option<String>,
}

impl<K> ChoiceItem<K> {
    pub fn new(key: K, label: impl Into<String>) -> Self {
        Self {
            key,
            label: label.into(),
            detail: None,
            group: None,
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }
}

/// Unified picker wrapping `octara_kit::popover` + `headless::SelectionModel` +
/// Bottom Sheet adaptation on `Breakpoint::Compact`.
///
/// - `<= 6` items: clean `PillRow + ✓` list (`MotionToken::Snappy`).
/// - `> 6` items: auto-searchable grouped list with `FramelessInput`.
pub struct ChoiceMenu<K: Clone + Eq + Hash + Display + 'static> {
    id: String,
    title: String,
    trigger: Arc<dyn Fn(&mut BuildCx<'_>) -> El>,
    items: Vec<ChoiceItem<K>>,
    selected: Binding<Option<K>>,
    placement: Placement,
    placeholder: String,
}

impl<K: Clone + Eq + Hash + Display + 'static> ChoiceMenu<K> {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        trigger: impl Fn(&mut BuildCx<'_>) -> El + 'static,
        items: Vec<ChoiceItem<K>>,
        selected: Binding<Option<K>>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            trigger: Arc::new(trigger),
            items,
            selected,
            placement: Placement::BELOW,
            placeholder: "Filter…".into(),
        }
    }

    pub fn placement(mut self, placement: Placement) -> Self {
        self.placement = placement;
        self
    }

    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    /// Returns whether this menu enables the inline search box (`items.len() > 6`).
    pub fn is_searchable(&self) -> bool {
        self.items.len() > CHOICE_MENU_SEARCH_THRESHOLD
    }

    #[ui]
    pub fn build(self, b: &mut BuildCx<'_>) -> El {
        let open = b.signal(false);
        let query = b.signal(String::new());
        let breakpoint = b.breakpoint();
        let compact = b.memo(move |r| r.get(breakpoint) == Breakpoint::Compact);
        let searchable = self.is_searchable();
        let items = Arc::new(self.items);
        let selected = self.selected;
        let id = self.id;
        let title = self.title;
        let placeholder = self.placeholder;
        let placement = self.placement;

        let selection = SelectionModel::single(b, selected);

        let list_id = id.clone();
        let list_view = move |_b: &mut BuildCx<'_>, close: Arc<dyn Fn(&mut WriteCx<'_>)>| {
            let items = items.clone();
            let placeholder = placeholder.clone();
            let id_prefix = list_id.clone();
            let mut body = col().w(rel(1.0)).min_w(0.0).gap(4.0);
            if searchable {
                body = body.child(
                    FramelessInput::single_line(query.into())
                        .placeholder(placeholder)
                        .autofocus(true)
                        .test_id(format!("{id_prefix}-filter"))
                        .build(),
                );
            }

            let rows = scoped(move |b| {
                let items = items.clone();
                let close = close.clone();
                let id_prefix = id_prefix.clone();
                let filtered = b.memo(move |r| {
                    let needle = r.with(query, |q| q.trim().to_ascii_lowercase());
                    items
                        .iter()
                        .filter(|item| {
                            needle.is_empty()
                                || item.label.to_ascii_lowercase().contains(&needle)
                                || item
                                    .detail
                                    .as_deref()
                                    .is_some_and(|d| d.to_ascii_lowercase().contains(&needle))
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                });
                keyed_by(
                    "choice-menu-items",
                    move |r| r.get(filtered),
                    move |_, current_items| {
                        let mut stack = col().w(rel(1.0)).min_w(0.0).gap(2.0);
                        let mut last_group: Option<&str> = None;
                        for item in current_items {
                            if let Some(group) = item.group.as_deref()
                                && last_group != Some(group)
                            {
                                last_group = Some(group);
                                stack = stack.child(
                                    text(group.to_owned())
                                        .px_2()
                                        .pt(6.0)
                                        .pb(2.0)
                                        .text_xs()
                                        .text_color(ColorToken::TextMuted)
                                        .select_none(),
                                );
                            }
                            let key = item.key.clone();
                            let key_check = item.key.clone();
                            let close_row = close.clone();
                            let mut label_col = col().min_w(0.0).child(
                                text(item.label.clone())
                                    .text_sm()
                                    .max_lines(1)
                                    .text_overflow(TextOverflow::Ellipsis),
                            );
                            if let Some(detail) = &item.detail {
                                label_col = label_col.child(
                                    text(detail.clone())
                                        .text_xs()
                                        .text_color(ColorToken::TextMuted)
                                        .max_lines(1)
                                        .text_overflow(TextOverflow::Ellipsis),
                                );
                            }
                            let checkmark = row().w(14.0).shrink(0.0).child(show(
                                move |r| selection.contains(r, &key_check),
                                |_| {
                                    icon(icons::CHECK.into())
                                        .size(13.0)
                                        .text_color(ColorToken::Text)
                                        .a11y_hidden()
                                },
                            ));
                            stack = stack.child(
                                PillRow::new(label_col)
                                    .inset_plumb(false)
                                    .trailing(checkmark)
                                    .test_id(format!("{id_prefix}-option-{}", item.key))
                                    .on_press(move |w| {
                                        selection.select(w, key.clone());
                                        haptic(w, HapticToken::Selection);
                                        close_row(w);
                                    }),
                            );
                        }
                        stack
                    },
                )
            });

            body.child(rows)
        };

        let trigger = self.trigger;
        let popover_state = PopoverState::new(b, open);
        let sheet_state = DialogState::new(b, open);

        let desktop_list = list_view.clone();
        let mobile_list = list_view;
        let desktop_id = id.clone();
        let mobile_id = id;

        let desktop_trigger = trigger.clone();
        let mobile_trigger = trigger;

        col()
            .shrink(0.0)
            .child(show(
                move |r| !r.get(compact),
                move |b| {
                    let close: Arc<dyn Fn(&mut WriteCx<'_>)> = Arc::new(move |w| {
                        popover_state.set_open(w, false);
                        w.set_if_changed(query, String::new());
                    });
                    let desktop_list = desktop_list.clone();
                    popover(popover_state)
                        .test_id(desktop_id.clone())
                        .trigger(desktop_trigger(b))
                        .popup(
                            PopupOptions::default()
                                .placement(placement)
                                .max_height(320.0),
                        )
                        .content(move |b| {
                            FloatingSurface::overlay()
                                .padding_steps(1.0)
                                .child(desktop_list(b, close.clone()))
                        })
                        .build(b)
                },
            ))
            .child(show(
                move |r| r.get(compact),
                move |b| {
                    let close: Arc<dyn Fn(&mut WriteCx<'_>)> = Arc::new(move |w| {
                        sheet_state.set_open(w, false);
                        w.set_if_changed(query, String::new());
                    });
                    let mobile_list = mobile_list.clone();
                    col()
                        .child(mobile_trigger(b).on_press(move |w| {
                            sheet_state.set_open(w, true);
                        }))
                        .child(
                            dialog(sheet_state)
                                .test_id(format!("{mobile_id}-sheet"))
                                .title(title.clone())
                                .adaptive_sheet(true)
                                .style_panel(|s| {
                                    s.bg(ColorToken::Surface)
                                        .border(0.0)
                                        .rounded_xl()
                                        .motion_smooth()
                                })
                                .content(move |b| mobile_list(b, close.clone()))
                                .build(),
                        )
                },
            ))
    }
}

/// Visual tone for an `ActionMenuItem`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ActionMenuTone {
    #[default]
    Default,
    Danger,
}

/// One row in an `ActionMenu` (ContextMenu / `···` / `⋯`).
#[derive(Clone)]
pub struct ActionMenuItem {
    pub id: String,
    pub label: String,
    pub shortcut: Option<String>,
    pub tone: ActionMenuTone,
    pub on_select: Arc<dyn Fn(&mut WriteCx<'_>)>,
}

impl ActionMenuItem {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        on_select: impl Fn(&mut WriteCx<'_>) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            shortcut: None,
            tone: ActionMenuTone::Default,
            on_select: Arc::new(on_select),
        }
    }

    pub fn shortcut(mut self, shortcut: impl Into<String>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    pub fn danger(mut self) -> Self {
        self.tone = ActionMenuTone::Danger;
        self
    }
}

/// Unified zero-line action menu (`FloatingSurface::Overlay` + `PillRow`, mono right-aligned
/// shortcuts, `Danger` tone, `6 px` group spacing, zero horizontal lines).
pub struct ActionMenu {
    groups: Vec<Vec<ActionMenuItem>>,
    test_id: Option<String>,
}

impl ActionMenu {
    pub fn new(groups: Vec<Vec<ActionMenuItem>>) -> Self {
        Self {
            groups,
            test_id: None,
        }
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut stack = col().min_w(180.0).gap(6.0);
        for group in self.groups {
            if group.is_empty() {
                continue;
            }
            let mut section = col().w(rel(1.0)).min_w(0.0).gap(2.0);
            for item in group {
                let on_select = item.on_select;
                let tone = item.tone;
                let mut label = text(item.label).text_sm().max_lines(1);
                if tone == ActionMenuTone::Danger {
                    label = label.text_color(ColorToken::Danger);
                }
                let mut pill = PillRow::new(label)
                    .inset_plumb(false)
                    .test_id(item.id)
                    .on_press(move |w| {
                        if tone == ActionMenuTone::Danger {
                            haptic(w, HapticToken::Warning);
                        }
                        on_select(w);
                    });
                if let Some(shortcut) = item.shortcut {
                    pill = pill.trailing(
                        text(shortcut)
                            .text_xs()
                            .text_family(FontFamilyToken::Mono)
                            .tabular_nums(true)
                            .text_color(ColorToken::TextMuted)
                            .select_none(),
                    );
                }
                section = section.child(pill);
            }
            stack = stack.child(section);
        }

        let mut surface = FloatingSurface::overlay().padding_steps(1.0).child(stack);
        if let Some(id) = self.test_id {
            surface = surface.test_id(id);
        }
        surface.build()
    }
}

impl IntoView for ActionMenu {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Zero-border global Command Palette frame wrapping `octara_kit::command_palette`
/// at `max-w: 560 px` with `MotionToken::Snappy` and Bottom Sheet adaptation on mobile.
/// Serves **⌘K** / **⌘P** *Go to Anything* and Phase 3 `octoii.ui.input` / `octoii.ui.pick`.
pub struct CommandPaletteFrame {
    state: CommandPaletteState,
    test_id: String,
    title: String,
}

impl CommandPaletteFrame {
    pub fn new(state: CommandPaletteState) -> Self {
        Self {
            state,
            test_id: "command-palette".into(),
            title: "Go to Anything".into(),
        }
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = id.into();
        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    #[ui]
    pub fn build(self) -> El {
        command_palette(self.state)
            .test_id(self.test_id)
            .title(self.title)
            .adaptive_sheet(true)
            .style_panel(|s| {
                s.max_w(560.0)
                    .bg(ColorToken::SurfaceElevated)
                    .border(0.0)
                    .rounded_xl()
                    .shadow_lg()
                    .motion_snappy()
            })
            .style_row(|s| s.rounded_lg().border(0.0).motion_color())
            .build()
    }
}

impl IntoView for CommandPaletteFrame {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
