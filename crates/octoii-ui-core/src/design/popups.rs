//! Product styling for Kit pickers.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, button, choice_row, headless::Choice, theme::parts::option_row};

use super::{surface::popover_style, tokens::SPACE_2};

pub fn picker_popup() -> PopupOptions {
    PopupOptions::default().surface_style(popover_style().p(SPACE_2).gap(SPACE_2))
}

pub fn picker_option(label: &'static str) -> El {
    option_row(button(label).sm().ghost().build())
        .justify(JustifyContent::Start)
        .when(State::SELECTED, |style| {
            style
                .bg(ColorToken::SurfaceSelected)
                .text_color(ColorToken::Text)
        })
}

pub fn choice_details(
    selected: Binding<Option<String>>,
) -> impl FnMut(&mut BuildCx<'_>, &String, RowSignal<Choice>) -> El + Clone + 'static {
    move |b, key, choice| {
        let selected_key = key.clone();
        row()
            .align(AlignItems::Center)
            .gap(SPACE_2)
            .child(
                choice_row(b, key, choice)
                    .max_lines(1)
                    .min_w(0.0)
                    .grow(1.0)
                    .text_color(ColorToken::Text),
            )
            .child(
                text(move |r: &mut ReadCx<'_>| {
                    r.try_with(choice, |choice| choice.description.clone())
                        .unwrap_or_default()
                })
                .max_w(rel(0.55))
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis)
                .text_color(ColorToken::TextMuted)
                .text_size(11.5),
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

#[cfg(test)]
mod tests {
    use super::*;
    use octara::{
        model::input::{HostReply, InteractionEvent},
        runtime::Input,
    };
    use octara_inspect::HeadlessDriver;
    use octara_kit::{
        ComboboxState, DialogState, PopoverState, combobox, dialog, headless::SelectionModel,
        popover,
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
                            .popup(picker_popup().min_width(160.0))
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
                            .popup(picker_popup().width(320.0))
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
                assert_eq!(
                    tree.visual(choice).background,
                    Some(theme.get(ColorToken::SurfaceSelected))
                );
                assert_eq!(tree.visual(choice).text, theme.get(ColorToken::Text));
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
