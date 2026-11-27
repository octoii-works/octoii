//! Anchored Kit surfaces with the application theme applied to their portal root.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, KitLocale, PickerOptions, PopupOptions, Size, button, choice_row,
    headless::{Choice, ComboboxState, PopoverState, Selection},
    parts::{editor_style, option_list, option_row, popup_surface},
};

use super::{surface::popover_frame, theme_portal, tokens::SPACE_2};

#[ui]
pub(crate) fn popover(
    id: &str,
    open: Binding<bool>,
    placement: Placement,
    trigger: El,
    content: impl FnMut(&mut BuildCx<'_>) -> El + 'static,
) -> El {
    anchored_popover(
        id,
        open,
        PopupOptions::default().placement(placement),
        trigger,
        None,
        || popup_surface(col()),
        content,
    )
}

#[ui]
pub(crate) fn picker_popover(
    b: &mut BuildCx<'_>,
    id: &str,
    open: Binding<bool>,
    options: PopupOptions,
    trigger: El,
    content: impl FnMut(&mut BuildCx<'_>) -> El + 'static,
) -> El {
    let (trigger, geometry) = popup_anchor(b, trigger, &options);
    anchored_popover(id, open, options, trigger, geometry, picker_frame, content)
}

fn anchored_popover(
    id: &str,
    open: Binding<bool>,
    options: PopupOptions,
    trigger: El,
    geometry: Option<Signal<Option<LayoutBox>>>,
    frame: fn() -> El,
    mut content: impl FnMut(&mut BuildCx<'_>) -> El + 'static,
) -> El {
    let state = PopoverState::controlled(open)
        .focus_trap(FocusTrapFeatures::INITIAL_FOCUS | FocusTrapFeatures::RESTORE_FOCUS);
    let trigger = state.button(trigger.test_id(id.to_owned()));
    let panel_id = format!("{id}-popover");
    state.overlay(
        trigger,
        options.placement,
        options.anchor_target,
        move |b| {
            let panel = popup_frame(frame(), &options, geometry)
                .test_id(panel_id.clone())
                .child(content(b));
            theme_portal(b, state.panel(panel))
        },
    )
}

fn picker_frame() -> El {
    popover_frame().p(SPACE_2).gap(SPACE_2)
}

fn popup_anchor(
    b: &mut BuildCx<'_>,
    trigger: El,
    options: &PopupOptions,
) -> (El, Option<Signal<Option<LayoutBox>>>) {
    if options.match_trigger_width {
        let geometry = b.signal(None);
        (trigger.observe_geometry(geometry), Some(geometry))
    } else {
        (trigger, None)
    }
}

fn popup_frame(
    mut frame: El,
    options: &PopupOptions,
    geometry: Option<Signal<Option<LayoutBox>>>,
) -> El {
    if options.width.is_some() || geometry.is_some() {
        frame = frame.min_w(Length::Auto);
    }
    if let Some(width) = options.width {
        frame = frame.w(width);
    }
    if let Some(geometry) = geometry {
        frame = frame.style_with(move |r, style| match r.get(geometry) {
            Some(bounds) => style.w(bounds.rect.w),
            None => style,
        });
    }
    if let Some(width) = options.min_width {
        frame = frame.min_w(width);
    }
    if let Some(height) = options.max_height {
        frame = frame.max_h(height).scroll_y();
    }
    if let Some(style) = &options.surface_style {
        frame = frame.style_patch(style);
    }
    frame
}

pub(crate) fn picker_option(label: &'static str) -> El {
    option_row(button(label, Size::Sm, ButtonVariant::Ghost))
        .justify(JustifyContent::Start)
        .when(State::SELECTED, |style| {
            style
                .bg(ColorToken::SurfaceSelected)
                .text_color(ColorToken::Text)
        })
}

pub(crate) struct ComboboxOptions {
    pub placeholder: &'static str,
    pub width: Option<f32>,
}

#[ui]
pub(crate) fn combobox(
    id: &'static str,
    label: &'static str,
    selected: Binding<Option<String>>,
    choices: ReadList<String, Choice>,
    options: ComboboxOptions,
    trigger: impl FnOnce(ReadSignal<String>) -> El + 'static,
) -> View {
    scope(format!("Combobox[{id}]"), move |b| {
        let state = ComboboxState::new(b, choices, Selection::Single(selected));
        let caption = b.memo(move |r| {
            selected
                .get(r)
                .and_then(|key| r.with_row(choices, &key, |choice| choice.map(|c| c.label.clone())))
                .unwrap_or_else(|| label.to_owned())
        });
        let trigger = trigger(caption)
            .test_id(id)
            .label(label)
            .a11y_value(caption);
        let popup = PopupOptions::default().width(options.width.unwrap_or(260.0));
        let (trigger, geometry) = popup_anchor(b, trigger, &popup);
        state.anchored_overlay(
            trigger,
            popup.placement,
            popup.anchor_target,
            move |b, state| {
                let editor = editor_style(input())
                    .test_id(format!("{id}-search"))
                    .label(KitLocale::get(b).search_label(label))
                    .w_full()
                    .autofocus()
                    .placeholder(options.placeholder);
                let panel = popup_frame(picker_frame(), &popup, geometry)
                    .test_id(format!("{id}-popover"))
                    .child(state.input(editor))
                    .child(combobox_list(b, id, label, state));
                theme_portal(b, panel)
            },
        )
    })
}

fn combobox_list(
    b: &mut BuildCx<'_>,
    id: &'static str,
    label: &'static str,
    state: ComboboxState<String>,
) -> El {
    let collection = state.collection();
    let list = option_list(col().test_id(format!("{id}-list")).label(label));
    let render = move |b: &mut BuildCx<'_>, key: &String, choice: RowSignal<String, Choice>| {
        let label = choice_row(b, key, choice.clone())
            .max_lines(1)
            .min_w(0.0)
            .grow(1.0);
        let description = text(move |r: &mut ReadCx<'_>| {
            choice.with(r, |choice| {
                choice
                    .map(|choice| choice.description.clone())
                    .unwrap_or_default()
            })
        })
        .max_w(rel(0.55))
        .max_lines(1)
        .text_overflow(TextOverflow::Ellipsis)
        .text_color(ColorToken::TextMuted)
        .text_size(11.5);
        let option_id = format!("{id}-option-{key}");
        let key = key.clone();
        let selected_key = key.clone();
        let option = row()
            .align(AlignItems::Center)
            .gap(SPACE_2)
            .test_id(option_id)
            .child(label)
            .child(description)
            .child(row().w(13.0).shrink(0.0).child(show(
                move |r| state.selection().contains(r, &selected_key),
                |_| icon(icons::CHECK.into()).size(13.0).a11y_hidden(),
            )));
        option_row(option)
            .when(State::SELECTED, |style| style.text_color(ColorToken::Text))
            .style_with(move |r, style| {
                if collection.active(r).as_ref() == Some(&key) {
                    style.bg(ColorToken::SurfaceSelected)
                } else {
                    style
                }
            })
    };
    let list = match PickerOptions::default() {
        PickerOptions::Standard => state.options(list, render),
        PickerOptions::Virtual(options) => state.virtual_options(b, list, options, render),
    };
    let no_results = KitLocale::get(b).no_results;
    col().shrink(1.0).min_h(0).child(list).child(show(
        move |r| r.len(collection.rows()) == 0,
        move |_| {
            text(no_results)
                .test_id(format!("{id}-empty"))
                .px(sp(3.0))
                .py(sp(2.0))
                .text_size(FontSizeToken::Sm)
                .text_color(ColorToken::TextMuted)
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::{
        model::input::{HostReply, InteractionEvent},
        runtime::Input,
    };
    use octara_inspect::HeadlessDriver;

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
                let patch = b.memo(move |r| {
                    ThemePatch::scope(match r.get(scheme) {
                        ColorScheme::Light => Theme::light(),
                        ColorScheme::Dark => Theme::dark(),
                    })
                });
                b.provide(patch);
                let open = b.signal(false);
                let choices = b.list_from([
                    ("example".to_owned(), Choice::new("Example")),
                    ("another".to_owned(), Choice::new("Another")),
                ]);
                col()
                    .theme_patch(patch)
                    .child(picker_popover(
                        b,
                        "menu",
                        open.into(),
                        PopupOptions::default().min_width(160.0),
                        text("Menu"),
                        |_| {
                            picker_option("Choice")
                                .test_id("menu-choice")
                                .selected(true)
                        },
                    ))
                    .child(combobox(
                        "picker",
                        "Picker",
                        selected.into(),
                        choices.read_only(),
                        ComboboxOptions {
                            placeholder: "Search",
                            width: Some(320.0),
                        },
                        |caption| text(caption),
                    ))
            })
            .unwrap();

        for (id, initial, updated, key) in [
            ("menu", ColorScheme::Light, ColorScheme::Dark, Key::Escape),
            ("picker", ColorScheme::Dark, ColorScheme::Light, Key::Enter),
        ] {
            let popup_id = format!("{id}-popover");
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
            let popup = tree.test_ids(&popup_id)[0];
            assert_eq!(tree.theme_at(popup).scheme, initial);
            let background = tree.visual(popup).background;

            app.update(|w| w.set(scheme, updated)).unwrap();
            let tree = app.runtime().window(window).unwrap().tree();
            assert_eq!(tree.test_ids(&popup_id), &[popup]);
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
                let highlight = Some(theme.get(ColorToken::SurfaceSelected));
                assert_ne!(tree.visual(example).background, highlight);
                assert_eq!(tree.visual(another).background, highlight);
                assert_eq!(tree.visual(example).text, theme.get(ColorToken::Text));
            } else {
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
            assert!(tree.test_ids(&popup_id).is_empty());
            assert_eq!(tree.focus(), Some(trigger));
        }
        app.update(|w| assert_eq!(w.get(selected).as_deref(), Some("another")))
            .unwrap();
    }
}
