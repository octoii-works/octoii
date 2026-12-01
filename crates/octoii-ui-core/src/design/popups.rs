//! Product metadata for Kit picker options.

use std::{fmt::Display, hash::Hash, sync::Arc};

use octara::{model::input::ContextMenuItem, prelude::*};
use octara_icons as icons;
use octara_kit::{
    Combobox, Select, button, choice_row,
    headless::{Choice, MenuState},
    theme::parts::{option_row, popup_surface},
};

use super::{controls::nav_row, workbench::HAIRLINE};

pub fn picker_option(label: &'static str) -> El {
    option_row(button(label).sm().ghost().build()).justify(JustifyContent::Start)
}

pub fn choice_checked<K: Clone + Eq + Hash + 'static>(
    selected: Binding<Option<K>>,
) -> impl FnMut(&mut BuildCx<'_>, &K, RowSignal<Choice>) -> El + Clone + 'static {
    move |b, key, choice| {
        let selected_key = key.clone();
        row()
            .align(AlignItems::Center)
            .gap_2()
            .child(choice_row(b, key, choice).max_lines(1).grow(1.0))
            .child(row().w(13.0).shrink(0.0).child(show(
                move |r| r.with(selected, |key| key.as_ref() == Some(&selected_key)),
                |_| {
                    icon(icons::CHECK.into())
                        .size(13.0)
                        .text_color(ColorToken::Text)
                        .a11y_hidden()
                },
            )))
    }
}

pub fn style_select_popover<K: Clone + Eq + Hash + Display + 'static, T: 'static>(
    picker: Select<K, T>,
) -> Select<K, T> {
    picker
        .style_panel(|style| {
            style
                .bg(ColorToken::SurfaceElevated)
                .border(1.0)
                .border_color(HAIRLINE)
                .rounded(8.0)
                .p(4.0)
        })
        .style_row(|style| style.rounded(5.0))
}

pub fn style_combobox_popover<K: Clone + Eq + Hash + Display + 'static, T: 'static, E: 'static>(
    picker: Combobox<K, T, E>,
) -> Combobox<K, T, E> {
    picker
        .style_panel(|style| {
            style
                .bg(ColorToken::SurfaceElevated)
                .border(1.0)
                .border_color(HAIRLINE)
                .rounded(8.0)
                .p(4.0)
        })
        .style_editor(|style| {
            style
                .border(0.0)
                .bg(ColorToken::Text.alpha(0.04))
                .rounded(6.0)
        })
        .style_row(|style| style.rounded(5.0))
}

pub fn render_select_or_combobox<K: Clone + Eq + Hash + Display + 'static>(_count: usize) -> bool {
    _count > 6
}

pub fn choice_details(
    selected: Binding<Option<String>>,
) -> impl FnMut(&mut BuildCx<'_>, &String, RowSignal<Choice>) -> El + Clone + 'static {
    move |b, key, choice| {
        let selected_key = key.clone();
        let description = move |r: &mut ReadCx<'_>| {
            r.try_with(choice, |choice| choice.description.clone())
                .unwrap_or_default()
        };
        row()
            .align(AlignItems::Center)
            .gap_2()
            .description(description)
            .child(choice_row(b, key, choice).max_lines(1).grow(1.0))
            .child(
                text(description)
                    .max_w(rel(0.55))
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis)
                    .text_muted()
                    .text_xs()
                    .a11y_hidden(),
            )
            .child(row().w(13.0).shrink(0.0).child(show(
                move |r| r.with(selected, |key| key.as_ref() == Some(&selected_key)),
                |_| {
                    icon(icons::CHECK.into())
                        .size(13.0)
                        .text_color(ColorToken::Text)
                        .a11y_hidden()
                },
            )))
    }
}

#[derive(Clone)]
pub struct ContextMenuAction {
    pub id: &'static str,
    pub test_id: String,
    pub label: &'static str,
    pub disabled: bool,
    pub on_select: Arc<dyn Fn(&mut WriteCx<'_>)>,
}

impl ContextMenuAction {
    pub fn new(
        id: &'static str,
        label: &'static str,
        on_select: impl Fn(&mut WriteCx<'_>) + 'static,
    ) -> Self {
        Self {
            id,
            test_id: id.to_owned(),
            label,
            disabled: false,
            on_select: Arc::new(on_select),
        }
    }

    pub fn test_id(mut self, test_id: impl Into<String>) -> Self {
        self.test_id = test_id.into();
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

pub fn attach_context_menu(
    b: &mut BuildCx<'_>,
    menu_id: impl Into<String>,
    aria_label: &'static str,
    element: El,
    build_actions: impl Fn(&mut WriteCx<'_>, &[ContextMenuItem]) -> Vec<ContextMenuAction>
    + Clone
    + 'static,
) -> El {
    let menu_id = menu_id.into();
    let menu: Signal<Option<(Option<AnchorTarget>, Vec<ContextMenuAction>)>> = b.signal(None);
    let on_context = build_actions.clone();
    let on_press_gesture = build_actions;

    element
        .on_context_menu(move |w, event| {
            let items = on_context(w, &event.items);
            if items.is_empty() {
                return false;
            }
            let anchor = event
                .position
                .map_or(AnchorTarget::Rect(event.rect), AnchorTarget::Point);
            w.set(menu, Some((Some(anchor), items)));
            true
        })
        .on_gesture(move |w, event| {
            let GestureEvent::LongPress {
                phase: GesturePhase::Started,
                ..
            } = event
            else {
                return false;
            };
            let items = on_press_gesture(w, &[]);
            if items.is_empty() {
                return false;
            }
            w.set(menu, Some((None, items)));
            true
        })
        .overlay_target(
            Placement::BELOW.align(Align::Start).fit(true),
            move |r: &mut ReadCx<'_>| r.with(menu, |state| state.as_ref().and_then(|(a, _)| *a)),
            move |r| r.with(menu, Option::is_some),
            move |b| {
                let actions = b.sample(menu).map_or_else(Vec::new, |(_, actions)| actions);
                let rows = b.list_from(actions.iter().map(|action| {
                    (
                        action.id,
                        Choice::new(action.label).disabled(action.disabled),
                    )
                }));
                let open = b.binding(
                    move |r| r.with(menu, Option::is_some),
                    move |w, open| {
                        if !open && w.with(menu, Option::is_some) {
                            w.set(menu, None);
                        }
                    },
                );
                let state = MenuState::new(b, open, rows);
                b.provide_close(move |w| state.set_open(w, false));
                state.items(
                    popup_surface(col())
                        .test_id(menu_id.clone())
                        .label(aria_label)
                        .bg(ColorToken::SurfaceElevated)
                        .border(1.0)
                        .border_color(HAIRLINE)
                        .rounded(8.0)
                        .min_w(160.0)
                        .p(4.0)
                        .children(actions.into_iter().map(|action| {
                            let id = action.id;
                            let on_select = action.on_select;
                            state.item(
                                nav_row(text(action.label))
                                    .test_id(action.test_id)
                                    .disabled(action.disabled)
                                    .on_press(move |w| {
                                        if w.with(menu, Option::is_some) {
                                            w.set(menu, None);
                                        }
                                        on_select(w);
                                    }),
                                &id,
                            )
                        })),
                )
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::{
        model::input::{HostReply, InteractionEvent},
        runtime::Input,
    };
    use octara_inspect::HeadlessDriver;
    use octara_kit::{
        ComboboxState, DialogState, PopoverState, PopupOptions, combobox, dialog,
        headless::SelectionModel, popover,
    };

    #[test]
    fn open_popups_retheme_in_place_and_keep_keyboard_interaction() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let (scheme, selected) = app
            .build(|b| {
                (
                    b.signal(ColorScheme::Light),
                    b.signal(Some("example".to_owned())),
                )
            })
            .unwrap();
        let window = app
            .open_window(WindowOptions::default(), move |b| {
                b.bind_window_theme(move |r| match r.get(scheme) {
                    ColorScheme::Light => Theme::light(),
                    ColorScheme::Dark => Theme::dark(),
                });
                let open = b.signal(false);
                let modal_open = b.signal(false);
                let choices = b.list_from([
                    ("example".to_owned(), Choice::new("Example")),
                    ("another".to_owned(), Choice::new("Another")),
                ]);
                let selection = SelectionModel::single(b, selected);
                let choices = ComboboxState::new(b, choices.read_only(), selection);
                col()
                    .child(
                        popover(PopoverState::controlled(open.into()))
                            .test_id("menu")
                            .popup(PopupOptions::default().min_width(160.0))
                            .trigger(text("Menu"))
                            .content(|_| {
                                picker_option("Choice")
                                    .test_id("menu-choice")
                                    .selected(true)
                            })
                            .build(b),
                    )
                    .child(
                        combobox(choices)
                            .test_id("picker")
                            .label("Picker")
                            .placeholder("Search")
                            .popup(PopupOptions::default().width(320.0))
                            .trigger(|caption| text(caption))
                            .render(choice_details(selected.into()))
                            .build(b),
                    )
                    .child(
                        button("Open dialog")
                            .sm()
                            .ghost()
                            .build()
                            .test_id("dialog-trigger")
                            .on_press(move |w| w.set(modal_open, true)),
                    )
                    .child(
                        dialog(DialogState::controlled(modal_open.into()))
                            .test_id("dialog")
                            .title("Dialog")
                            .content(|_| text("Dialog content")),
                    )
            })
            .unwrap();

        for (id, popup_id, initial, updated, key) in [
            (
                "menu",
                "menu-popover",
                ColorScheme::Light,
                ColorScheme::Dark,
                Key::Escape,
            ),
            (
                "picker",
                "picker-popover",
                ColorScheme::Dark,
                ColorScheme::Light,
                Key::Enter,
            ),
            (
                "dialog-trigger",
                "dialog",
                ColorScheme::Light,
                ColorScheme::Dark,
                Key::Escape,
            ),
        ] {
            let tree = app.runtime().window(window).unwrap().tree();
            let trigger = tree.test_ids(id)[0];
            let target = tree.guard(trigger);
            for action in [A11yAction::Focus, A11yAction::Press] {
                app.dispatch(
                    window,
                    Input::Host(HostReply::AccessibilityAction { target, action }),
                )
                .unwrap();
            }
            let tree = app.runtime().window(window).unwrap().tree();
            let popup = tree.test_ids(popup_id)[0];
            assert_eq!(tree.theme_at(popup).scheme, initial);
            let background = tree.visual(popup).background;

            app.update(|w| w.set(scheme, updated)).unwrap();
            let tree = app.runtime().window(window).unwrap().tree();
            assert_eq!(tree.test_ids(popup_id), &[popup]);
            assert_eq!(tree.theme_at(popup).scheme, updated);
            assert_ne!(tree.visual(popup).background, background);

            if id == "picker" {
                assert_eq!(tree.focus(), Some(tree.test_ids("picker-search")[0]));
                app.dispatch(
                    window,
                    Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                        Key::Down,
                        Modifiers::empty(),
                    ))),
                )
                .unwrap();
                let tree = app.runtime().window(window).unwrap().tree();
                let example = tree.test_ids("picker-option-example")[0];
                let another = tree.test_ids("picker-option-another")[0];
                assert_eq!(tree.semantics(example).unwrap().selected, Some(true));
                assert_eq!(tree.semantics(another).unwrap().selected, Some(false));
                let theme = tree.theme_at(popup);
                let highlight = Some(theme.get(ColorToken::SurfacePressed));
                assert_ne!(tree.visual(example).background, highlight);
                assert_eq!(tree.visual(another).background, highlight);
            } else if id == "menu" {
                let choice = tree.test_ids("menu-choice")[0];
                let theme = tree.theme_at(popup);
                assert_eq!(tree.visual(choice).text, theme.get(ColorToken::Accent));
            }
            app.dispatch(
                window,
                Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                    key,
                    Modifiers::empty(),
                ))),
            )
            .unwrap();
            let tree = app.runtime().window(window).unwrap().tree();
            assert!(tree.test_ids(popup_id).is_empty());
            assert_eq!(tree.focus(), Some(trigger));
        }
        app.update(|w| assert_eq!(w.get(selected).as_deref(), Some("another")))
            .unwrap();
    }
}
