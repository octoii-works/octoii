//! Borderless multiline Markdown composition and an inline attachment tray.

use std::rc::Rc;

use octara::prelude::*;
use octara_kit::{
    OverlayExt,
    icons::{ARROW_UP, CARET_DOWN, FILE_TEXT, IMAGE, LINK, PAPERCLIP, STOP, X},
    text_area,
};
use octara_markdown::{Completion, MarkdownComposer, TriggerConfig, TriggerQuery};

use super::{
    controls::{ActionTone, action_button, action_target, icon_action},
    surfaces::{FloatingMaterial, floating_panel},
    theme::{DesignTheme, GLASS_RIM},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttachmentKind {
    Cite,
    File,
    Image,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposerAttachment {
    pub id: String,
    pub label: String,
    pub kind: AttachmentKind,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ComposerOptions {
    pub markdown: String,
    pub attachments: Vec<ComposerAttachment>,
    pub running: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ComposerAction {
    Send(String),
    Stop,
    AddAttachment,
    RemoveAttachment(String),
    Model(String),
    Mode(String),
    Isolation(String),
    Command(String),
}

type ComposerHandler = dyn Fn(&mut WriteCx<'_>, ComposerAction);

#[ui]
pub fn floating_composer(
    b: &mut BuildCx<'_>,
    theme: DesignTheme,
    options: ComposerOptions,
    on_action: impl Fn(&mut WriteCx<'_>, ComposerAction) + 'static,
) -> El {
    let draft = b.signal(options.markdown);
    let attachments = b.signal(options.attachments);
    let running = b.signal(options.running);
    let model = b.signal("Balanced".to_owned());
    let mode = b.signal("Ask".to_owned());
    let isolation = b.signal("Shared".to_owned());
    let on_action: Rc<ComposerHandler> = Rc::new(on_action);
    let composer = MarkdownComposer::bind_with_triggers(
        b,
        draft,
        [TriggerConfig::new('/'), TriggerConfig::new('@')],
    );
    let submit = {
        let on_action = on_action.clone();
        move |w: &mut WriteCx<'_>| {
            let markdown = w.get(draft);
            if !w.get(running) && !markdown.trim().is_empty() {
                composer.set_markdown(w, "");
                w.set_if_changed(running, true);
                on_action(w, ComposerAction::Send(markdown));
            }
        }
    };
    let source = composer_editor(draft.into(), "composer-editor", submit.clone());
    let editor = composer.editor_with_completion(b, source, |_, query| suggestions(query), {
        let on_action = on_action.clone();
        move |w, completion| {
            if let Some(command) = completion.action_key() {
                on_action(w, ComposerAction::Command(command.into()));
            }
        }
    });
    let tray = attachment_tray(b, attachments, on_action.clone());
    let model_menu = choice_menu(
        b,
        theme,
        "composer-model",
        "Model",
        ComposerChoice {
            value: model,
            options: &["Balanced", "Fast", "Deep"],
            event: ComposerAction::Model,
        },
        on_action.clone(),
    );
    let mode_menu = choice_menu(
        b,
        theme,
        "composer-mode",
        "Run mode",
        ComposerChoice {
            value: mode,
            options: &["Plan", "Ask", "Auto", "Full"],
            event: ComposerAction::Mode,
        },
        on_action.clone(),
    );
    let isolation_menu = choice_menu(
        b,
        theme,
        "composer-isolation",
        "Profile and isolation",
        ComposerChoice {
            value: isolation,
            options: &["Shared", "Worktree"],
            event: ComposerAction::Isolation,
        },
        on_action.clone(),
    );
    composer_surface("floating-composer")
        .child(tray)
        .child(editor)
        .child(composer_controls(
            (model_menu, mode_menu, isolation_menu),
            hstack()
                .spacing(6)
                .align(Align::Center)
                .child(icon_action(
                    "composer-attach",
                    "Add attachment",
                    PAPERCLIP,
                    false,
                    {
                        let handler = on_action.clone();
                        move |w| handler(w, ComposerAction::AddAttachment)
                    },
                ))
                .child(keyed(move |r| r.get(running), {
                    let on_action = on_action.clone();
                    move |_, working| {
                        if *working {
                            let handler = on_action.clone();
                            composer_end_action(
                                "composer-stop",
                                "Stop",
                                STOP,
                                ActionTone::Subtle,
                                move |w| {
                                    w.set_if_changed(running, false);
                                    handler(w, ComposerAction::Stop);
                                },
                            )
                        } else {
                            composer_end_action(
                                "composer-send",
                                "Send",
                                ARROW_UP,
                                ActionTone::Primary,
                                submit.clone(),
                            )
                            .disabled(move |r: &mut ReadCx<'_>| {
                                r.with(draft, |markdown| markdown.trim().is_empty())
                            })
                        }
                    }
                })),
        ))
}

#[ui]
pub(crate) fn composer_editor(
    value: Binding<String>,
    id: &str,
    submit: impl Fn(&mut WriteCx<'_>) + 'static,
) -> TextInput {
    text_area(value)
        .plain()
        .rows(1, 6)
        .label("Message")
        .placeholder("Ask Octoii, or type / for commands")
        .test_id(id.to_owned())
        .fill_width()
        .min_width(0)
        .configure_editor(|input| input.padding(0).cursor(CursorStyle::IBeam))
        .build()
        .submit_on_enter()
        .on_submit(submit)
}

#[ui]
pub(crate) fn composer_surface(id: &str) -> El {
    vstack()
        .fill_width()
        .min_width(0)
        .padding(12)
        .spacing(8)
        .test_id(id.to_owned())
        .background(ColorToken::Elevated)
        .shape(Shape::Concentric)
        .corner_radius(16)
        .border(1)
        .border_color(GLASS_RIM)
        .shadow(Elevation::Flat)
}

#[ui]
pub(crate) fn composer_controls(leading: impl IntoView, trailing: impl IntoView) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .wrap(FlexWrap::Wrap)
        .spacing(8)
        .align(Align::Center)
        .child(
            hstack()
                .grow(1.)
                .min_width(0)
                .wrap(FlexWrap::Wrap)
                .align(Align::Center)
                .spacing(6)
                .child(leading),
        )
        .child(trailing)
}

fn suggestions(query: &TriggerQuery) -> Vec<Completion> {
    let query_text = query.query.to_lowercase();
    if query.trigger == '/' {
        return [
            ("Schedule", "schedule"),
            ("Memory", "memory"),
            ("Cite", "cite"),
        ]
        .into_iter()
        .filter(|(label, _)| label.to_lowercase().contains(&query_text))
        .map(|(label, key)| Completion::action(label, key))
        .collect();
    }
    [
        ("Workspace notes", "memory://gallery/workspace-notes"),
        ("Process 1", "proc://gallery/1"),
        ("Review.md", "octoii-fixture://gallery/review.md"),
    ]
    .into_iter()
    .filter(|(label, _)| label.to_lowercase().contains(&query_text))
    .map(|(label, destination)| Completion::new(label, destination))
    .collect()
}

#[ui]
pub(crate) fn composer_end_action(
    id: &str,
    label: &str,
    glyph: octara_kit::icons::PhosphorIcon,
    tone: ActionTone,
    on_press: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let (background, foreground) = match tone {
        ActionTone::Primary => (ColorToken::Accent, ColorToken::OnAccent),
        _ => (ColorToken::FillSelected, ColorToken::Label),
    };
    action_target(
        id,
        label,
        hstack()
            .size(32)
            .shrink(0.)
            .align(Align::Center)
            .distribute(Distribute::Center)
            .shape(Shape::Circle)
            .background(background)
            .foreground(foreground)
            .child(icon(glyph.filled()).size(16).decorative()),
        move |w| {
            w.notify_module(HapticToken::ImpactLight);
            on_press(w);
        },
    )
    .tooltip(label.to_owned())
}

#[ui]
fn attachment_tray(
    b: &mut BuildCx<'_>,
    attachments: Signal<Vec<ComposerAttachment>>,
    on_action: Rc<ComposerHandler>,
) -> El {
    let items = b.derive_list(move |r| {
        r.with(attachments, |items| {
            items
                .iter()
                .map(|item| (item.id.clone(), item.clone()))
                .collect::<Vec<_>>()
        })
    });
    hstack()
        .fill_width()
        .min_width(0)
        .wrap(FlexWrap::Wrap)
        .spacing(6)
        .test_id("composer-attachment-tray")
        .visible_when(move |r: &mut ReadCx<'_>| !r.with(attachments, Vec::is_empty))
        .child(each(items, move |b, _, item| {
            attachment_pill(b.read(|r| r.get(item)), attachments, on_action.clone())
        }))
}

#[ui]
fn attachment_pill(
    item: ComposerAttachment,
    attachments: Signal<Vec<ComposerAttachment>>,
    on_action: Rc<ComposerHandler>,
) -> El {
    let glyph = match item.kind {
        AttachmentKind::Cite => LINK,
        AttachmentKind::Image => IMAGE,
        AttachmentKind::File => FILE_TEXT,
    };
    let label = if item.kind == AttachmentKind::Cite {
        format!("Cite · {}", item.label)
    } else {
        item.label.clone()
    };
    let id = item.id;
    attachment_chip(
        glyph,
        text(label).min_width(0).truncate().font(Font::Caption),
        icon_action(
            &format!("composer-remove-{id}"),
            &format!("Remove {}", item.label),
            X,
            false,
            {
                let id = id.clone();
                move |w| {
                    w.update(attachments, |items| items.retain(|other| other.id != id));
                    on_action(w, ComposerAction::RemoveAttachment(id.clone()));
                }
            },
        ),
    )
    .test_id(format!("composer-attachment-{id}"))
}

#[ui]
pub(crate) fn attachment_chip(
    glyph: octara_kit::icons::PhosphorIcon,
    label: impl IntoView,
    remove: impl IntoView,
) -> El {
    hstack()
        .min_width(0)
        .max_width(240)
        .min_height(28)
        .padding(Edges::horizontal(8))
        .spacing(4)
        .align(Align::Center)
        .background(ColorToken::FillHover)
        .shape(Shape::Capsule)
        .select_none()
        .child(
            icon(glyph.to_icon())
                .size(14)
                .foreground(ColorToken::LabelSecondary)
                .decorative(),
        )
        .child(label)
        .child(remove)
}

struct ComposerChoice {
    value: Signal<String>,
    options: &'static [&'static str],
    event: fn(String) -> ComposerAction,
}

#[ui]
fn choice_menu(
    b: &mut BuildCx<'_>,
    theme: DesignTheme,
    id: &'static str,
    label: &'static str,
    choice: ComposerChoice,
    on_action: Rc<ComposerHandler>,
) -> El {
    let ComposerChoice {
        value,
        options,
        event,
    } = choice;
    let open = b.signal(false);
    action_target(
        id,
        label,
        hstack()
            .min_height(28)
            .padding(Edges::horizontal(6))
            .align(Align::Center)
            .spacing(4)
            .shape(Shape::Capsule)
            .hover(|p| p.background(ColorToken::FillHover))
            .child(
                text(move |r: &mut ReadCx<'_>| r.get(value))
                    .font(Font::Caption)
                    .decorative(),
            )
            .child(
                icon(CARET_DOWN.to_icon())
                    .size(12)
                    .foreground(ColorToken::LabelSecondary)
                    .decorative(),
            ),
        move |w| w.update(open, |value| *value = !*value),
    )
    .popover(open.into(), move |layer| {
        let handler = on_action.clone();
        layer.content(move |_| {
            let body = vstack()
                .width(140)
                .spacing(2)
                .children(options.iter().map(|&option| {
                    let handler = handler.clone();
                    action_button(
                        &format!("{id}-{option}"),
                        option,
                        ActionTone::Ghost,
                        move |w| {
                            w.set_if_changed(value, option.to_owned());
                            w.set_if_changed(open, false);
                            handler(w, event(option.to_owned()));
                        },
                    )
                }));
            floating_panel(
                &format!("{id}-menu"),
                theme,
                FloatingMaterial::Regular,
                body,
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design::theme::InterfaceStyle;
    use octara::{
        model::input::{InteractionEvent, Key, KeyEvent, Modifiers},
        runtime::Input,
    };
    use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

    #[test]
    fn native_composer_keeps_shift_enter_and_removes_an_attachment() {
        let calls = Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(
                AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), {
                    let calls = calls.clone();
                    move |b| {
                        floating_composer(
                            b,
                            DesignTheme::new(ColorScheme::Light, InterfaceStyle::Classic),
                            ComposerOptions {
                                markdown: "Review draft".into(),
                                attachments: vec![ComposerAttachment {
                                    id: "excerpt".into(),
                                    label: "Review.md".into(),
                                    kind: AttachmentKind::Cite,
                                }],
                                running: false,
                            },
                            move |_, action| calls.borrow_mut().push(action),
                        )
                    }
                })),
            )
            .unwrap()[0];
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let target = tree.guard(tree.test_ids("composer-remove-excerpt")[0]);
        assert!(
            driver
                .execute(AgentRequest::new(
                    Some(window),
                    AgentCommand::Act {
                        target,
                        action: AgentAction::Semantic {
                            action: SemanticAction::Activate
                        },
                    }
                ))
                .ok
        );
        assert_eq!(
            calls.borrow().as_slice(),
            &[ComposerAction::RemoveAttachment("excerpt".into())]
        );
        driver
            .app_mut()
            .update_window(window, |w| w.focus("composer-editor"))
            .unwrap();
        driver
            .dispatch(
                window,
                Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                    Key::Enter,
                    Modifiers::SHIFT,
                ))),
            )
            .unwrap();
        assert_eq!(calls.borrow().len(), 1);
        driver
            .dispatch(
                window,
                Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                    Key::Enter,
                    Modifiers::empty(),
                ))),
            )
            .unwrap();
        assert!(
            matches!(calls.borrow().get(1), Some(ComposerAction::Send(draft)) if draft.contains("Review draft") && draft.contains('\n'))
        );
        assert_eq!(
            driver
                .app()
                .runtime()
                .window(window)
                .unwrap()
                .tree()
                .test_ids("composer-stop")
                .len(),
            1
        );
    }
}
