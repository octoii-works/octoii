//! Anchored Kit surfaces with the application theme applied to their portal root.

use octara::prelude::*;
use octara_kit::{
    KitLocale, PickerOptions, choice_row,
    headless::{Choice, ComboboxState, PopoverState, Selection},
    parts::{editor_style, option_list, option_row, popup_surface},
};

use super::theme_portal;

#[ui]
pub(crate) fn popover(
    id: &str,
    open: Binding<bool>,
    placement: Placement,
    trigger: El,
    mut content: impl FnMut(&mut BuildCx<'_>) -> El + 'static,
) -> El {
    let state = PopoverState::controlled(open)
        .focus_trap(FocusTrapFeatures::INITIAL_FOCUS | FocusTrapFeatures::RESTORE_FOCUS);
    let trigger = state.button(trigger.test_id(id.to_owned()));
    let panel_id = format!("{id}-popover");
    state.overlay(trigger, placement, None, move |b| {
        let panel = popup_surface(col())
            .test_id(panel_id.clone())
            .child(content(b));
        theme_portal(b, state.panel(panel))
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
        state.anchored_overlay(trigger, Placement::BELOW, None, move |b, state| {
            let editor = editor_style(input())
                .test_id(format!("{id}-search"))
                .label(KitLocale::get(b).search_label(label))
                .w_full()
                .autofocus()
                .placeholder(options.placeholder);
            let panel = popup_surface(col()).test_id(format!("{id}-popover")).w(260);
            let panel = match options.width {
                Some(width) => panel.min_w(Length::Auto).w(width),
                None => panel,
            };
            let panel = panel
                .child(state.input(editor))
                .child(combobox_list(b, id, label, state));
            theme_portal(b, panel)
        })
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
    let render = move |b: &mut BuildCx<'_>, key: &String, choice| {
        let option = choice_row(b, key, choice).test_id(format!("{id}-option-{key}"));
        let key = key.clone();
        option_row(option).style_with(move |r, style| {
            if collection.active(r).as_ref() == Some(&key) {
                style.bg(ColorToken::SurfacePressed)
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
            .build(|b| (b.signal(ColorScheme::Light), b.signal(None::<String>)))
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
                let choices = b.list_from([("example".to_owned(), Choice::new("Example"))]);
                col()
                    .theme_patch(patch)
                    .child(popover(
                        "menu",
                        open.into(),
                        Placement::BELOW,
                        text("Menu"),
                        |_| text("Contents"),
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
            let target = tree.guard(tree.test_ids(id)[0]);
            app.dispatch(
                window,
                Input::Host(HostReply::AccessibilityAction {
                    target,
                    action: A11yAction::Press,
                }),
            )
            .unwrap();
            let tree = app.runtime().window(window).unwrap().tree();
            let popup = tree.test_ids(&popup_id)[0];
            assert_eq!(tree.theme_at(popup).scheme, initial);
            let background = tree.visual(popup).background;

            app.update(|w| w.set(scheme, updated)).unwrap();
            let tree = app.runtime().window(window).unwrap().tree();
            assert_eq!(tree.test_ids(&popup_id), &[popup]);
            assert_eq!(tree.theme_at(popup).scheme, updated);
            assert_ne!(tree.visual(popup).background, background);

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
        }
        app.update(|w| assert_eq!(w.get(selected).as_deref(), Some("example")))
            .unwrap();
    }
}
