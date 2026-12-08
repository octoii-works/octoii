//! Borderless controls for Octoii chrome and Settings.

use std::{cell::RefCell, ops::RangeInclusive, rc::Rc};

use octara::prelude::*;
use octara_kit::{headless::RovingFocus, icons, search_field, switch, theme::parts::focus_outline};

use super::{
    icons::{IconState, PhosphorIcon, icon},
    theme::{DANGER_ACTION_LABEL, SEGMENT_ACTIVE},
    tokens::{CHROME_CURSOR, MOBILE_CONTROL_HEIGHT, TEXT_CURSOR},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionTone {
    Primary,
    Subtle,
    Danger,
    Ghost,
}

#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    pub label: &'a str,
    pub icon: Option<PhosphorIcon>,
}

pub(super) fn selection_reader(
    selected: impl IntoProp<bool>,
) -> impl Fn(&mut ReadCx<'_>) -> bool + Clone + 'static {
    let selected = Rc::new(RefCell::new(selected.into_prop()));
    move |r| match &mut *selected.borrow_mut() {
        Prop::Static(value) => *value,
        Prop::Dyn(read) => read(r),
    }
}

/// Native button semantics and keyboard focus for controls with custom content.
#[ui]
pub(crate) fn action_target(
    id: &str,
    label: &str,
    content: El,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    focus_outline(content)
        .test_id(id.to_owned())
        .label(label.to_owned())
        .semantic_role(SemanticRole::Button)
        .focusable()
        .select_none()
        .cursor(CHROME_CURSOR)
        .on_tap(activate)
}

#[ui]
pub fn icon_action(
    id: &str,
    label: &str,
    glyph: PhosphorIcon,
    selected: impl IntoProp<bool>,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let read = selection_reader(selected);
    let state = read.clone();
    let glyph_id = format!("{id}-glyph");
    let target = hstack()
        .size(28)
        .shrink(0.)
        .align(Align::Center)
        .distribute(Distribute::Center)
        .shape(Shape::Capsule)
        .foreground(ColorToken::LabelSecondary)
        .hover(|p| {
            p.background(ColorToken::FillHover)
                .foreground(ColorToken::Label)
        })
        .for_state(State::SELECTED, |p| {
            p.background(ColorToken::FillSelected)
                .foreground(ColorToken::Label)
        })
        .pressed(|p| p.background(ColorToken::FillPressed))
        .for_input_mode(InputMode::Touch, |p| {
            p.min_width(MOBILE_CONTROL_HEIGHT)
                .min_height(MOBILE_CONTROL_HEIGHT)
        })
        .child(keyed(read, move |_, active| {
            icon(
                &glyph_id,
                glyph,
                if *active {
                    IconState::Active
                } else {
                    IconState::Idle
                },
                16,
            )
            .decorative()
        }));
    action_target(id, label, target, activate)
        .selected(state)
        .tooltip(label.to_owned())
}

#[ui]
pub fn action_button(
    id: &str,
    label: &str,
    tone: ActionTone,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let (fill, hover, pressed, ink): (ColorValue, ColorValue, ColorValue, ColorValue) = match tone {
        ActionTone::Primary => (
            ColorToken::Accent.into(),
            ColorToken::AccentHover.into(),
            ColorToken::AccentPressed.into(),
            ColorToken::OnAccent.into(),
        ),
        ActionTone::Subtle => (
            ColorToken::FillSelected.into(),
            ColorToken::FillHover.into(),
            ColorToken::FillPressed.into(),
            ColorToken::Label.into(),
        ),
        ActionTone::Danger => (
            ColorToken::Danger.alpha(0.035),
            ColorToken::Danger.alpha(0.05),
            ColorToken::Danger.alpha(0.065),
            DANGER_ACTION_LABEL.into(),
        ),
        ActionTone::Ghost => (
            Color::TRANSPARENT.into(),
            ColorToken::FillHover.into(),
            ColorToken::FillPressed.into(),
            ColorToken::Label.into(),
        ),
    };
    action_target(
        id,
        label,
        hstack()
            .min_height(32)
            .padding(Edges::xy(12, 4))
            .align(Align::Center)
            .distribute(Distribute::Center)
            .shape(Shape::Capsule)
            .background(fill)
            .foreground(ink)
            .for_state(State::HOVER, |p| p.background(hover))
            .for_state(State::PRESSED, |p| p.background(pressed))
            .for_input_mode(InputMode::Touch, |p| p.min_height(MOBILE_CONTROL_HEIGHT))
            .child(text(label.to_owned()).font(Font::Subheadline).decorative()),
        activate,
    )
}

#[ui]
pub fn toggle_switch(id: &str, label: &str, value: Binding<bool>) -> El {
    switch(value)
        .label(label.to_owned())
        .test_id(id.to_owned())
        .style_track(|p| {
            p.width(34)
                .height(22)
                .padding(Edges::horizontal(2))
                .border(0)
                .ring(0)
                .background(ColorToken::FillSelected)
        })
        .style_thumb(|p| p.size(16).border(0).shadow(Elevation::Flat))
        .build()
        .min_height(28)
        .select_none()
        .cursor(CHROME_CURSOR)
}

#[ui]
pub fn segmented_pill(
    b: &mut BuildCx<'_>,
    id: &str,
    label: &str,
    value: Binding<usize>,
    segments: &[Segment<'_>],
) -> El {
    let children = segments
        .iter()
        .enumerate()
        .map(|(index, segment)| {
            let option_id = format!("{id}-option-{index}");
            let active = b.memo(move |r| r.get(value) == index);
            let glyph_id = format!("{option_id}-glyph");
            let glyph = segment.icon.map(|glyph| {
                keyed(
                    move |r| r.get(active),
                    move |_, active| {
                        icon(
                            &glyph_id,
                            glyph,
                            if *active {
                                IconState::Active
                            } else {
                                IconState::Idle
                            },
                            14,
                        )
                        .decorative()
                    },
                )
            });
            let cell = hstack()
                .grow(1.)
                .basis(0)
                .min_height(28)
                .padding(Edges::xy(8, 4))
                .spacing(4)
                .align(Align::Center)
                .distribute(Distribute::Center)
                .shape(Shape::Capsule)
                .foreground(ColorToken::LabelSecondary)
                .hover(|p| p.background(ColorToken::FillHover))
                .for_state(State::CHECKED, |p| {
                    p.background(SEGMENT_ACTIVE)
                        .foreground(ColorToken::Label)
                        .shadow(Shadows::custom([BoxShadow::new(
                            0.0,
                            1.0,
                            Color::BLACK.with_alpha(0.08),
                        )
                        .blur_radius(2.0)]))
                })
                .pressed(|p| p.background(ColorToken::FillPressed))
                .for_input_mode(InputMode::Touch, |p| p.min_height(MOBILE_CONTROL_HEIGHT))
                .child(glyph)
                .child(
                    text(segment.label.to_owned())
                        .font(Font::Subheadline)
                        .decorative(),
                );
            action_target(&option_id, segment.label, cell, move |w| {
                w.notify_module(HapticToken::Selection);
                w.set_if_changed(value, index);
            })
            .semantic_role(SemanticRole::Toggle)
            .checked(active)
            .focus_preferred(active)
        })
        .collect::<Vec<_>>();
    RovingFocus::horizontal()
        .wrap()
        .activate_on_navigation()
        .group(
            hstack()
                .test_id(id.to_owned())
                .label(label.to_owned())
                .semantic_role(SemanticRole::Select)
                .shape(Shape::Capsule)
                .background(ColorToken::Elevated)
                .spacing(2)
                .padding(2)
                .children(children),
        )
}

#[ui]
pub(crate) fn segmented_pill_custom(
    b: &mut BuildCx<'_>,
    id: &str,
    label: &str,
    value: Binding<usize>,
    segments: &[(&str, Icon)],
) -> El {
    let children = segments
        .iter()
        .enumerate()
        .map(|(index, (text_label, vector_icon))| {
            let option_id = format!("{id}-option-{index}");
            let active = b.memo(move |r| r.get(value) == index);
            let cell = hstack()
                .grow(1.)
                .basis(0)
                .min_height(28)
                .padding(Edges::xy(10, 4))
                .spacing(5)
                .align(Align::Center)
                .distribute(Distribute::Center)
                .shape(Shape::Capsule)
                .foreground(ColorToken::LabelSecondary)
                .hover(|p| p.background(ColorToken::FillHover))
                .for_state(State::CHECKED, |p| {
                    p.background(SEGMENT_ACTIVE)
                        .foreground(ColorToken::Label)
                        .shadow(Shadows::custom([BoxShadow::new(
                            0.0,
                            1.0,
                            Color::BLACK.with_alpha(0.08),
                        )
                        .blur_radius(2.0)]))
                })
                .pressed(|p| p.background(ColorToken::FillPressed))
                .for_input_mode(InputMode::Touch, |p| p.min_height(MOBILE_CONTROL_HEIGHT))
                .child(
                    octara::icon(vector_icon.clone())
                        .test_id(format!("{option_id}-glyph"))
                        .size(16)
                        .fixed()
                        .decorative(),
                )
                .child(
                    text((*text_label).to_owned())
                        .font(Font::Subheadline)
                        .decorative(),
                );
            action_target(&option_id, text_label, cell, move |w| {
                w.notify_module(HapticToken::Selection);
                w.set_if_changed(value, index);
            })
            .semantic_role(SemanticRole::Toggle)
            .checked(active)
            .focus_preferred(active)
        })
        .collect::<Vec<_>>();
    RovingFocus::horizontal()
        .wrap()
        .activate_on_navigation()
        .group(
            hstack()
                .test_id(id.to_owned())
                .label(label.to_owned())
                .semantic_role(SemanticRole::Select)
                .shape(Shape::Capsule)
                .background(ColorToken::Elevated)
                .spacing(2)
                .padding(2)
                .children(children),
        )
}

#[ui]
fn step_button(
    id: &str,
    label: &str,
    paint: PhosphorIcon,
    disabled: impl IntoProp<bool>,
    step: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    icon_action(id, label, paint, false, step).disabled(disabled)
}

#[ui]
pub fn inline_stepper(id: &str, label: &str, value: Binding<u8>, bounds: RangeInclusive<u8>) -> El {
    let (min, max) = (*bounds.start(), *bounds.end());
    let decrease = step_button(
        &format!("{id}-decrease"),
        &format!("Decrease {label}"),
        icons::MINUS,
        move |r: &mut ReadCx<'_>| min > max || r.get(value) <= min,
        move |w| {
            let current = w.get(value);
            if min <= max && current > min {
                w.set_if_changed(value, (current - 1).min(max));
            }
        },
    );
    let increase = step_button(
        &format!("{id}-increase"),
        &format!("Increase {label}"),
        icons::PLUS,
        move |r: &mut ReadCx<'_>| min > max || r.get(value) >= max,
        move |w| {
            let current = w.get(value);
            if min <= max && current < max {
                w.set_if_changed(value, (current + 1).max(min));
            }
        },
    );
    hstack()
        .test_id(id.to_owned())
        .label(label.to_owned())
        .shape(Shape::Capsule)
        .background(ColorToken::Elevated)
        .align(Align::Center)
        .padding(2)
        .child(decrease)
        .child(
            text(move |r: &mut ReadCx<'_>| r.get(value).to_string())
                .test_id(format!("{id}-value"))
                .font(Font::Subheadline)
                .style(StyleProp::TabularNums(true))
                .min_width(28)
                .text_align(TextAlign::Center)
                .select_none(),
        )
        .child(increase)
}

#[ui]
pub fn frameless_search(
    b: &mut BuildCx<'_>,
    id: &str,
    label: &str,
    placeholder: &str,
    value: Binding<String>,
) -> El {
    frameless_search_with_editor(b, id, label, placeholder, value, |editor| editor)
}

#[ui]
pub(crate) fn frameless_search_with_editor(
    b: &mut BuildCx<'_>,
    id: &str,
    label: &str,
    placeholder: &str,
    value: Binding<String>,
    configure: impl FnOnce(TextInput) -> TextInput + 'static,
) -> El {
    search_field(value)
        .test_id(id.to_owned())
        .input_id(format!("{id}-input"))
        .label(label.to_owned())
        .placeholder(placeholder.to_owned())
        .configure_editor(|editor| {
            editor
                .padding(Edges::xy(4, 4))
                .min_height(28)
                .border(0)
                .ring(0)
                .background(Color::TRANSPARENT)
                .cursor(TEXT_CURSOR)
        })
        .configure_editor(configure)
        .build(b)
        .fill_width()
        .min_width(0)
        .min_height(32)
        .shape(Shape::Capsule)
        .padding(Edges::horizontal(8))
        .background(ColorToken::Elevated)
        .border(0)
        .ring(0)
        .for_state(State::FOCUS_WITHIN, |p| {
            p.background(ColorToken::FillSelected).border(0).ring(0)
        })
}

#[ui]
pub fn keycap(id: &str, legend: &str) -> El {
    let mut glyphs = Vec::new();
    let mut start = 0;
    for (position, key) in legend.char_indices() {
        let Some(glyph) = key_glyph(key) else {
            continue;
        };
        if start < position {
            glyphs.push(key_text(&legend[start..position]));
        }
        glyphs.push(
            icon(
                &format!("{id}-glyph-{position}"),
                glyph,
                IconState::Idle,
                12,
            )
            .decorative(),
        );
        start = position + key.len_utf8();
    }
    if start < legend.len() {
        glyphs.push(key_text(&legend[start..]));
    }
    hstack()
        .test_id(id.to_owned())
        .label(legend.to_owned())
        .semantic_role(SemanticRole::Text)
        .select_none()
        .min_width(22)
        .min_height(22)
        .padding(Edges::xy(4, 2))
        .spacing(2)
        .distribute(Distribute::Center)
        .align(Align::Center)
        .shape(Shape::Concentric)
        .corner_radius(6)
        .background(ColorToken::FillHover)
        .foreground(ColorToken::LabelSecondary)
        .children(glyphs)
}

#[ui]
fn key_text(value: &str) -> El {
    text(value.to_owned())
        .font(Font::Caption)
        .style(StyleProp::TabularNums(true))
        .decorative()
}

fn key_glyph(key: char) -> Option<PhosphorIcon> {
    Some(match key {
        '⌘' => icons::COMMAND,
        '⌥' => icons::OPTION,
        '⇧' => icons::ARROW_FAT_UP,
        '⌃' => icons::CARET_UP,
        '↩' => icons::ARROW_BEND_DOWN_LEFT,
        '⇥' => icons::ARROW_LINE_RIGHT,
        '⌫' => icons::BACKSPACE,
        '←' => icons::ARROW_LEFT,
        '↑' => icons::ARROW_UP,
        '→' => icons::ARROW_RIGHT,
        '↓' => icons::ARROW_DOWN,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use octara::{
        model::input::{InteractionEvent, Key, KeyEvent, Modifiers},
        runtime::Input,
    };
    use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

    use super::*;

    #[test]
    fn native_controls_have_names_and_handle_activation_and_keyboard_selection() {
        let app =
            AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), |b| {
                let active = b.signal(false);
                let choice = b.signal(0_usize);
                let scale = b.signal(12_u8);
                let query = b.signal(String::new());
                vstack()
                    .width(320)
                    .spacing(8)
                    .child(toggle_switch(
                        "control-toggle",
                        "Glass panes",
                        active.into(),
                    ))
                    .child(segmented_pill(
                        b,
                        "control-layout",
                        "Toolbar layout",
                        choice.into(),
                        &[
                            Segment {
                                label: "Left",
                                icon: Some(icons::SIDEBAR_SIMPLE),
                            },
                            Segment {
                                label: "Above",
                                icon: None,
                            },
                        ],
                    ))
                    .child(inline_stepper(
                        "control-scale",
                        "Font size",
                        scale.into(),
                        12..=13,
                    ))
                    .child(frameless_search(
                        b,
                        "control-search",
                        "Find a setting",
                        "Search Settings",
                        query.into(),
                    ))
                    .child(keycap("control-keys", "⇧⌘N"))
                    .child(
                        text(move |r: &mut ReadCx<'_>| {
                            format!(
                                "{}:{}:{}:{}",
                                r.get(active),
                                r.get(choice),
                                r.get(scale),
                                r.get(query)
                            )
                        })
                        .test_id("state"),
                    )
            }));
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(app).unwrap()[0];
        let runtime = driver.app().runtime().window(window).unwrap();
        let tree = runtime.tree();
        for id in ["control-toggle", "control-layout", "control-search"] {
            assert!(
                tree.subtree(tree.test_ids(id)[0]).all(|node| {
                    runtime.geometry(node).is_none_or(|layout| {
                        let border = layout.border;
                        [border.top, border.right, border.bottom, border.left]
                            .into_iter()
                            .all(|edge| edge == 0.)
                    })
                }),
                "unexpected control border in {id}"
            );
        }
        let activate = |driver: &mut HeadlessDriver, id: &str| {
            let tree = driver.app().runtime().window(window).unwrap().tree();
            let target = tree.guard(tree.test_ids(id)[0]);
            let receipt = driver.execute(AgentRequest::new(
                Some(window),
                AgentCommand::Act {
                    target,
                    action: AgentAction::Semantic {
                        action: SemanticAction::Activate,
                    },
                },
            ));
            assert!(receipt.ok, "could not activate {id}: {receipt:?}");
        };
        activate(&mut driver, "control-toggle");
        activate(&mut driver, "control-scale-increase");
        driver
            .app_mut()
            .update_window(window, |w| w.focus("control-layout-option-0"))
            .unwrap();
        driver
            .dispatch(
                window,
                Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                    Key::Right,
                    Modifiers::empty(),
                ))),
            )
            .unwrap();

        driver
            .app_mut()
            .update_window(window, |w| w.focus("control-search-input"))
            .unwrap();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let editor = tree.test_ids("control-search-input")[0];
        assert_eq!(tree.focus(), Some(editor));
        assert!(tree.editor(editor).is_some());
        assert_eq!(
            tree.semantics(editor).unwrap().label.as_deref(),
            Some("Find a setting")
        );
        let target = tree.guard(editor);
        let edit = driver.execute(AgentRequest::new(
            Some(window),
            AgentCommand::Act {
                target,
                action: AgentAction::Semantic {
                    action: SemanticAction::SetText("Pane".into()),
                },
            },
        ));
        assert!(edit.ok, "{edit:?}");
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert_eq!(
            tree.text(tree.test_ids("state")[0]).unwrap().text.as_ref(),
            "true:1:13:Pane"
        );
        assert_eq!(tree.test_ids("control-keys-glyph-0").len(), 1);
        assert_eq!(tree.test_ids("control-keys-glyph-3").len(), 1);
        let audit = driver.execute(AgentRequest::new(Some(window), AgentCommand::Audit));
        assert!(
            audit.ok && audit.findings.as_ref().is_some_and(Vec::is_empty),
            "{audit:?}"
        );
    }
}
