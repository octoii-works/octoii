//! Floating navigation and the device setup surface.

use std::rc::Rc;

use octara::{model::paint::IconShape, prelude::*};
use octara_kit::icons::{ARROW_RIGHT, CARET_RIGHT, DEVICE_MOBILE, PLUS};

use super::{
    controls::{ActionTone, action_button, frameless_search, keycap},
    surfaces::{FloatingMaterial, floating_panel},
    theme::{DesignTheme, InterfaceStyle},
    tokens::CLAMPED_SCROLL_Y,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaletteItem {
    pub title: String,
    pub keys: Vec<String>,
    pub submenu: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaletteAction {
    Execute(usize),
    Rebind(usize),
    Dismiss,
}

type PaletteHandler = dyn Fn(&mut WriteCx<'_>, PaletteAction);

#[ui]
pub fn command_palette_view(
    b: &mut BuildCx<'_>,
    theme: DesignTheme,
    items: Vec<PaletteItem>,
    on_action: impl Fn(&mut WriteCx<'_>, PaletteAction) + 'static,
) -> El {
    let selected = b.signal((!items.is_empty()).then_some(0));
    let query = b.signal(String::new());
    let items: Rc<[PaletteItem]> = items.into();
    let on_action: Rc<PaletteHandler> = Rc::new(on_action);
    let visible = b.derive_list({
        let items = items.clone();
        move |r| {
            r.with(query, |query| {
                items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| matches_filter(&item.title, query))
                    .map(|(index, item)| (index, item.clone()))
                    .collect::<Vec<_>>()
            })
        }
    });
    let input = b.binding(move |r| r.get(query), {
        let items = items.clone();
        move |w, value: String| {
            let first = items
                .iter()
                .position(|item| matches_filter(&item.title, &value));
            w.set_if_changed(query, value);
            w.set_if_changed(selected, first);
        }
    });
    for (chord, delta) in [("up", -1), ("down", 1)] {
        let items = items.clone();
        b.on_chord(chord.parse().expect("palette movement chord"), move |w| {
            let matches = w.with(query, |query| {
                items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| matches_filter(&item.title, query))
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>()
            });
            let current = w
                .get(selected)
                .and_then(|index| matches.iter().position(|&item| item == index));
            let next = current.map_or(0, |index| {
                index
                    .saturating_add_signed(delta)
                    .min(matches.len().saturating_sub(1))
            });
            w.set_if_changed(selected, matches.get(next).copied());
        });
    }
    for (chord, action) in [
        ("enter", PaletteAction::Execute as fn(usize) -> _),
        ("mod+enter", PaletteAction::Rebind),
    ] {
        let on_action = on_action.clone();
        b.on_chord(chord.parse().expect("palette command chord"), move |w| {
            if let Some(index) = w.get(selected) {
                on_action(w, action(index));
            }
        });
    }
    b.on_chord("escape".parse().expect("palette dismiss chord"), {
        let handler = on_action.clone();
        move |w| handler(w, PaletteAction::Dismiss)
    });
    let body = vstack()
        .fill_width()
        .min_width(0)
        .padding(12)
        .spacing(8)
        .child(frameless_search(
            b,
            "palette-search",
            "Search commands",
            "Search commands",
            input,
        ))
        .child(
            vstack()
                .min_height(80)
                .max_height(224)
                .scroll(Axis::Vertical)
                .scroll_policy(CLAMPED_SCROLL_Y)
                .spacing(2)
                .child(each(visible, move |b, index, row| {
                    palette_row(b.read(|r| r.get(row)), *index, selected, on_action.clone())
                }))
                .child(
                    text("No matching commands")
                        .foreground(ColorToken::LabelSecondary)
                        .padding(12)
                        .visible_when(move |r: &mut ReadCx<'_>| r.get(selected).is_none()),
                ),
        )
        .child(
            hstack()
                .min_height(30)
                .align(Align::Center)
                .wrap(FlexWrap::Wrap)
                .spacing(12)
                .select_none()
                .child(key_hint("palette-rebind-key", "⌘↩", "Change keybinding"))
                .child(key_hint("palette-action-key", "↩", "Action"))
                .child(key_hint("palette-dismiss-key", "Esc", "Dismiss")),
        );
    floating_panel(
        "command-palette",
        theme.style,
        FloatingMaterial::Thick,
        body,
    )
    .fill_width()
    .max_width(480)
    .min_width(0)
}

#[ui]
fn palette_row(
    item: PaletteItem,
    index: usize,
    selected: Signal<Option<usize>>,
    on_action: Rc<PaletteHandler>,
) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .height(36)
        .padding(Edges::horizontal(12))
        .spacing(8)
        .align(Align::Center)
        .shape(Shape::Capsule)
        .select_none()
        .cursor(CursorStyle::PointingHand)
        .test_id(format!("palette-item-{index}"))
        .semantic_role(SemanticRole::Button)
        .focusable()
        .label(item.title.clone())
        .on_focus(move |w| {
            w.set_if_changed(selected, Some(index));
        })
        .on_hover(move |w, entered| {
            if entered {
                w.set_if_changed(selected, Some(index));
            }
        })
        .on_tap(move |w| on_action(w, PaletteAction::Execute(index)))
        .style_with(move |r, style| {
            if r.get(selected) == Some(index) {
                style
                    .background(ColorToken::Accent)
                    .foreground(ColorToken::OnAccent)
            } else {
                style.foreground(ColorToken::Label)
            }
        })
        .child(text(item.title).grow(1.).min_width(0).truncate())
        .child(
            hstack()
                .width(112)
                .shrink(0.)
                .align(Align::Center)
                .distribute(Distribute::End)
                .spacing(6)
                .child(text(item.keys.join(" ")).font(Font::Caption))
                .child(
                    hstack()
                        .width(14)
                        .align(Align::Center)
                        .child(item.submenu.then(|| {
                            keyed(
                                move |r| r.get(selected) == Some(index),
                                move |_, active| {
                                    icon(if *active {
                                        CARET_RIGHT.filled()
                                    } else {
                                        CARET_RIGHT.to_icon()
                                    })
                                    .size(12)
                                },
                            )
                        })),
                ),
        )
}

#[ui]
pub(crate) fn key_hint(id: &str, key: &str, label: &str) -> El {
    hstack()
        .test_id(format!("{id}-hint"))
        .align(Align::Center)
        .spacing(4)
        .child(keycap(id, key))
        .child(
            text(label)
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary),
        )
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ActivityStatus {
    Blocked,
    Error,
    Working,
    Done,
}

impl ActivityStatus {
    fn heading(self) -> &'static str {
        match self {
            Self::Blocked => "Blocked",
            Self::Error => "Error",
            Self::Working => "Working",
            Self::Done => "Recent done",
        }
    }

    fn color(self) -> ColorToken {
        match self {
            Self::Blocked => ColorToken::Warning,
            Self::Error => ColorToken::Danger,
            Self::Working => ColorToken::Accent,
            Self::Done => ColorToken::Success,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityItem {
    pub title: String,
    pub detail: String,
    pub status: ActivityStatus,
}

#[derive(PartialEq)]
struct ActivityRows<T>(Vec<(T, ActivityItem)>);

impl<T> std::fmt::Display for ActivityRows<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("activity-results")
    }
}

#[ui]
pub fn activity_popover_view(
    b: &mut BuildCx<'_>,
    theme: DesignTheme,
    items: Vec<ActivityItem>,
    on_select: impl Fn(&mut WriteCx<'_>, usize) + 'static,
) -> El {
    activity_popover(
        b,
        theme.style,
        move |_| items.iter().cloned().enumerate().collect(),
        on_select,
    )
}

#[ui]
pub(crate) fn activity_popover<T: Clone + PartialEq + 'static>(
    b: &mut BuildCx<'_>,
    style: InterfaceStyle,
    mut items: impl FnMut(&mut ReadCx<'_>) -> Vec<(T, ActivityItem)> + 'static,
    on_select: impl Fn(&mut WriteCx<'_>, T) + 'static,
) -> El {
    let query = b.signal(String::new());
    let rows = b.memo(move |r| items(r));
    let on_select = Rc::new(on_select);
    let body = vstack()
        .fill_width()
        .min_width(0)
        .padding(12)
        .spacing(8)
        .child(text("Activity").font(Font::Subheadline).select_none())
        .child(
            vstack()
                .min_height(80)
                .max_height(284)
                .scroll(Axis::Vertical)
                .scroll_policy(CLAMPED_SCROLL_Y)
                .child(keyed(
                    move |r| {
                        let query = r.get(query);
                        let mut rows = r.get(rows);
                        rows.retain(|(_, item)| {
                            matches_filter(
                                &format!(
                                    "{} {} {}",
                                    item.title,
                                    item.detail,
                                    item.status.heading()
                                ),
                                &query,
                            )
                        });
                        rows.sort_by_key(|(_, item)| item.status);
                        ActivityRows(rows)
                    },
                    move |_, ActivityRows(rows)| {
                        let mut list = vstack().fill_width().spacing(2);
                        if rows.is_empty() {
                            return list.align(Align::Center).padding(16).child(
                                text("No matching activity").foreground(ColorToken::LabelSecondary),
                            );
                        }
                        let mut group = None;
                        for (index, (target, item)) in rows.iter().enumerate() {
                            if group != Some(item.status) {
                                group = Some(item.status);
                                list = list.child(
                                    text(item.status.heading())
                                        .font(Font::Caption)
                                        .foreground(ColorToken::LabelSecondary)
                                        .padding(Edges::xy(8, 4))
                                        .select_none(),
                                );
                            }
                            let target = target.clone();
                            let on_select = on_select.clone();
                            list = list.child(activity_row(index, item.clone(), move |w| {
                                on_select(w, target.clone());
                            }));
                        }
                        list
                    },
                )),
        )
        .child(frameless_search(
            b,
            "activity-filter",
            "Filter activity",
            "Filter",
            query.into(),
        ));
    floating_panel("activity-popover", style, FloatingMaterial::Regular, body)
        .width(360)
        .min_width(0)
}

#[ui]
fn activity_row(
    index: usize,
    item: ActivityItem,
    on_select: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .min_height(40)
        .align(Align::Center)
        .spacing(8)
        .padding(Edges::horizontal(8))
        .shape(Shape::Concentric)
        .corner_radius(8)
        .hover(|style| style.background(ColorToken::FillHover))
        .select_none()
        .cursor(CursorStyle::PointingHand)
        .test_id(format!("activity-item-{index}"))
        .semantic_role(SemanticRole::Button)
        .focusable()
        .label(format!("{} · {}", item.title, item.status.heading()))
        .on_tap(on_select)
        .child(
            vstack()
                .size(6)
                .shape(Shape::Circle)
                .background(item.status.color())
                .decorative(),
        )
        .child(
            vstack()
                .grow(1.)
                .min_width(0)
                .child(text(item.title).truncate())
                .child(
                    text(item.detail)
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary)
                        .truncate(),
                ),
        )
        .child(
            icon(ARROW_RIGHT.to_icon())
                .size(12)
                .foreground(ColorToken::LabelTertiary),
        )
}

fn matches_filter(text: &str, query: &str) -> bool {
    let text = text.to_lowercase();
    query
        .split_whitespace()
        .all(|word| text.contains(&word.to_lowercase()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Setup {
    Pair,
    Host,
}

impl std::fmt::Display for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Pair => "pair",
            Self::Host => "host",
        })
    }
}

#[ui]
pub fn device_setup_card(b: &mut BuildCx<'_>, show_pairing: bool) -> El {
    let setup = b.signal(show_pairing.then_some(Setup::Pair));
    vstack().fill_width().min_width(0).padding(16).spacing(14)
        .material(Material::Surface).shape(Shape::Concentric).corner_radius(crate::design::tokens::PANE_RADIUS)
        .test_id("device-setup-card")
        .child(vstack().spacing(4).child(text("Use Octoii on other devices").font(Font::Subheadline))
            .child(text("Connect a device or add a dedicated Host.").font(Font::Caption).foreground(ColorToken::LabelSecondary)))
        .child(hstack().fill_width().min_width(0).wrap(FlexWrap::Wrap).spacing(12)
            .child(device_option("device-pair", "Use on iOS & iPadOS", DEVICE_MOBILE, "Pairing QR", move |w| {
                w.update(setup, |active| *active = (*active != Some(Setup::Pair)).then_some(Setup::Pair));
            }))
            .child(device_option("device-host", "Set up a new Host", PLUS, "View setup steps", move |w| {
                w.update(setup, |active| *active = (*active != Some(Setup::Host)).then_some(Setup::Host));
            })))
        .child(show(move |r| r.get(setup) == Some(Setup::Pair), move |_| {
            hstack().align(Align::Center).wrap(FlexWrap::Wrap).spacing(12).test_id("device-pair-fixture")
                .child(pairing_fixture())
                .child(vstack().min_width(0).spacing(4)
                    .child(text("Fixture pairing").font(Font::Subheadline))
                    .child(text("Verification code 284 617").select_none())
                    .child(text("The QR payload is for visual review only.").font(Font::Caption).foreground(ColorToken::LabelSecondary).text_wrap(TextWrap::Words)))
        }))
        .child(show(move |r| r.get(setup) == Some(Setup::Host), move |_| {
            vstack().spacing(4).test_id("device-host-setup")
                .child(text("Host setup").font(Font::Subheadline))
                .child(text("Verify the release on the remote Host, start its resident service, and compare the pairing code on both devices.")
                    .text_wrap(TextWrap::Words).foreground(ColorToken::LabelSecondary))
        }))
}

#[ui]
fn device_option(
    id: &str,
    title: &str,
    glyph: octara_kit::icons::PhosphorIcon,
    action: &str,
    on_press: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    vstack()
        .test_id(format!("{id}-option"))
        .basis(220)
        .grow(1.)
        .min_width(0)
        .spacing(8)
        .padding(12)
        .background(ColorToken::Elevated)
        .shape(Shape::Concentric)
        .corner_radius(crate::design::tokens::CARD_RADIUS)
        .child(
            hstack()
                .min_width(0)
                .align(Align::Center)
                .spacing(8)
                .child(icon(glyph.to_icon()).size(20))
                .child(text(title.to_owned()).text_wrap(TextWrap::Words)),
        )
        .child(
            action_button(id, action, ActionTone::Subtle, on_press).align_self(AlignItems::Start),
        )
}

#[ui]
fn pairing_fixture() -> El {
    // QR Model 2, offline fixture payload "Octoii Gallery fixture pairing".
    const ROWS: [u32; 29] = [
        0x1fccec7f, 0x1055f041, 0x1754bf5d, 0x1742db5d, 0x17598f5d, 0x10441941, 0x1fd5557f,
        0xd5300, 0x7d3087d, 0x1fdceeb1, 0x7b5e274, 0xbf0a020, 0x412d476, 0x15df8cb0, 0x36415e1,
        0x12914eb5, 0xc330179, 0x1df8e2af, 0x327fd71, 0x10a4ad81, 0x15fac56d, 0x91f9f00, 0x15c0a7f,
        0x1b194d41, 0x11f21f5d, 0x20ef15d, 0xff3e75d, 0xb951241, 0x56a8f7f,
    ];
    let mut path = Path::new();
    for (y, row) in ROWS.into_iter().enumerate() {
        for x in 0..29 {
            if row & (1 << x) != 0 {
                let x = (x * 4 + 16) as f32;
                let y = (y * 4 + 16) as f32;
                path = path
                    .move_to(Point::new(x, y))
                    .line_to(Point::new(x + 4., y))
                    .line_to(Point::new(x + 4., y + 4.))
                    .line_to(Point::new(x, y + 4.))
                    .close();
            }
        }
    }
    icon(Icon::new(
        "fixture-qr",
        Rect::new(0., 0., 148., 148.),
        [IconShape {
            path,
            style: PathStyle::Fill(FillRule::NonZero),
        }],
    ))
    .foreground(Color::BLACK)
    .size(148)
    .shrink(0.)
    .background(Color::WHITE)
    .test_id("device-pair-qr")
    .label("Fixture QR code")
    .semantic_role(SemanticRole::Media)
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
    fn palette_navigation_and_footer_commands_dispatch_exact_actions() {
        let calls = Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(
                AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), {
                    let calls = calls.clone();
                    move |b| {
                        command_palette_view(
                            b,
                            DesignTheme::new(ColorScheme::Light, InterfaceStyle::Glass),
                            vec![
                                PaletteItem {
                                    title: "New session".into(),
                                    keys: vec!["⌘N".into()],
                                    submenu: false,
                                },
                                PaletteItem {
                                    title: "Open tools".into(),
                                    keys: vec!["⇧⌘T".into()],
                                    submenu: true,
                                },
                            ],
                            move |_, event| calls.borrow_mut().push(event),
                        )
                    }
                })),
            )
            .unwrap()[0];
        for (key, modifiers) in [
            (Key::Down, Modifiers::empty()),
            (Key::Enter, Modifiers::META),
            (Key::Enter, Modifiers::empty()),
            (Key::Escape, Modifiers::empty()),
        ] {
            driver
                .dispatch(
                    window,
                    Input::Interaction(InteractionEvent::Key(KeyEvent::new(key, modifiers))),
                )
                .unwrap();
        }
        assert_eq!(
            &*calls.borrow(),
            &[
                PaletteAction::Rebind(1),
                PaletteAction::Execute(1),
                PaletteAction::Dismiss
            ]
        );
    }

    #[test]
    fn pairing_opens_a_labeled_vector_fixture() {
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(
                AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), |b| {
                    device_setup_card(b, false)
                })),
            )
            .unwrap()[0];
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(tree.test_ids("device-pair-qr").is_empty());
        let target = tree.guard(tree.test_ids("device-pair")[0]);
        let receipt = driver.execute(AgentRequest::new(
            Some(window),
            AgentCommand::Act {
                target,
                action: AgentAction::Semantic {
                    action: SemanticAction::Activate,
                },
            },
        ));
        assert!(receipt.ok, "{receipt:?}");
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [qr] = tree.test_ids("device-pair-qr") else {
            panic!("missing fixture code")
        };
        assert!(
            tree.icon(*qr)
                .is_some_and(|icon| icon.shapes[0].path.commands().len() > 500)
        );
    }
}
