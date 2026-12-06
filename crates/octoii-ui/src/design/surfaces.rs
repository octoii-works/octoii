//! Window panes, grouped settings and floating surfaces.

use std::{cell::Cell, rc::Rc};

use octara::prelude::*;
use octara_kit::{
    icon_button,
    icons::{ARROW_SQUARE_OUT, ARROWS_OUT_SIMPLE, COLUMNS_PLUS_RIGHT, ROWS_PLUS_BOTTOM, X},
};

use super::{
    icons::{IconState, PhosphorIcon, icon},
    theme::{DesignTheme, GROUPED_RULE, InterfaceStyle},
    tokens::*,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PaneDensity {
    #[default]
    Comfortable,
    Compact,
}

impl PaneDensity {
    pub const fn gap(self) -> i32 {
        match self {
            Self::Comfortable => PANE_GAP,
            Self::Compact => COMPACT_PANE_GAP,
        }
    }

    pub const fn header_height(self) -> i32 {
        match self {
            Self::Comfortable => PANE_HEADER,
            Self::Compact => COMPACT_PANE_HEADER,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PaneMaterial {
    #[default]
    Opaque,
    Glass,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PaneHeader {
    #[default]
    Quiet,
    ShowOnHover,
}

#[derive(Clone, Debug)]
pub struct PaneFrame {
    pub title: String,
    pub icon: PhosphorIcon,
    pub focused: bool,
    pub density: PaneDensity,
    pub material: PaneMaterial,
    pub header: PaneHeader,
}

impl PaneFrame {
    pub fn new(title: impl Into<String>, icon: PhosphorIcon) -> Self {
        Self {
            title: title.into(),
            icon,
            focused: false,
            density: PaneDensity::default(),
            material: PaneMaterial::default(),
            header: PaneHeader::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaneAction {
    SplitRight,
    SplitDown,
    PopOut,
    Zoom,
    Close,
}

impl PaneAction {
    const ALL: [Self; 5] = [
        Self::SplitRight,
        Self::SplitDown,
        Self::PopOut,
        Self::Zoom,
        Self::Close,
    ];

    fn presentation(self) -> (&'static str, &'static str, PhosphorIcon) {
        match self {
            Self::SplitRight => ("split-right", "Split right", COLUMNS_PLUS_RIGHT),
            Self::SplitDown => ("split-down", "Split down", ROWS_PLUS_BOTTOM),
            Self::PopOut => ("pop-out", "Pop out", ARROW_SQUARE_OUT),
            Self::Zoom => ("zoom", "Zoom pane", ARROWS_OUT_SIMPLE),
            Self::Close => ("close", "Close pane", X),
        }
    }
}

#[ui]
pub fn pane_frame(
    cx: &mut BuildCx<'_>,
    id: &str,
    theme: DesignTheme,
    pane: PaneFrame,
    body: El,
    on_action: impl Fn(&mut WriteCx<'_>, PaneAction) + 'static,
) -> El {
    let id = id.to_owned();
    let title = pane.title.clone();
    let hovered = cx.signal(false);
    let focused = pane.focused;
    let material = match (theme.style, pane.material) {
        (InterfaceStyle::Glass, PaneMaterial::Glass) => Material::GlassThin,
        _ => Material::Surface,
    };
    let overlay = pane.header == PaneHeader::ShowOnHover;
    let on_action = Rc::new(on_action);
    let header = {
        let id = id.clone();
        move || pane_header(&id, &pane, hovered, on_action.clone())
    };
    let header = if overlay {
        show(
            move |read| focused || read.get(hovered),
            move |_| {
                header()
                    .absolute()
                    .top(0)
                    .left(0)
                    .right(0)
                    .background(ColorToken::Surface)
                    .transition(Transition::fade())
            },
        )
    } else {
        header().into_view()
    };
    let pane = vstack()
        .test_id(id)
        .semantic_role(SemanticRole::Region)
        .label(title)
        .relative()
        .align(Align::Stretch)
        .shape(Shape::Concentric)
        .clipped()
        .material(material)
        .shadow(Z0)
        .foreground(ColorToken::Label)
        .cursor(CHROME_CURSOR)
        .on_hover(move |write, inside| write.set(hovered, inside));
    let pane = if material == Material::Surface {
        pane.background(ColorToken::Surface.alpha(0.98))
    } else {
        pane
    };
    // The overlay follows the body in paint order, while ordinary chrome leads it.
    if overlay {
        pane.child((body, header))
    } else {
        pane.child((header, body))
    }
}

#[ui]
fn pane_header(
    id: &str,
    pane: &PaneFrame,
    hovered: Signal<bool>,
    on_action: Rc<impl Fn(&mut WriteCx<'_>, PaneAction) + 'static>,
) -> El {
    let focused = pane.focused;
    let header = format!("{id}-header");
    hstack()
        .test_id(header.clone())
        .height(pane.density.header_height())
        .fixed()
        .align(Align::Center)
        .spacing(SPACE_6)
        .padding(Edges::horizontal(SPACE_8))
        .cursor(CHROME_CURSOR)
        .select_none()
        .foreground(move |read: &mut ReadCx<'_>| {
            if focused || read.get(hovered) {
                ColorToken::Label
            } else {
                ColorToken::LabelSecondary
            }
        })
        .child((
            icon(
                &format!("{header}-glyph"),
                pane.icon,
                if focused {
                    IconState::Active
                } else {
                    IconState::Idle
                },
                ICON_GLYPH,
            ),
            text(pane.title.clone())
                .test_id(format!("{header}-title"))
                .font(Font::Subheadline)
                .font_weight(Weight::Medium)
                .truncate()
                .expand()
                .select_none(),
            show(move |read| focused || read.get(hovered), {
                let id = id.to_owned();
                move |_| pane_actions(&id, on_action.clone())
            }),
        ))
}

#[ui]
fn pane_actions(id: &str, on_action: Rc<impl Fn(&mut WriteCx<'_>, PaneAction) + 'static>) -> El {
    hstack()
        .test_id(format!("{id}-actions"))
        .align(Align::Center)
        .spacing(SPACE_2)
        .fixed()
        .select_none()
        .transition(Transition::fade())
        .children(PaneAction::ALL.into_iter().map(|action| {
            let on_action = on_action.clone();
            let (suffix, label, glyph) = action.presentation();
            icon_button(glyph)
                .label(label)
                .test_id(format!("{id}-{suffix}"))
                .icon_size(ICON_GLYPH)
                .size(ICON_CONTROL)
                .min_width(ICON_CONTROL)
                .min_height(ICON_CONTROL)
                .padding(0)
                .border(0)
                .background(Color::TRANSPARENT)
                .on_tap(move |write| on_action(write, action))
                .build()
                .shape(Shape::Capsule)
                .cursor(CHROME_CURSOR)
                .foreground(ColorToken::LabelSecondary)
                .select_none()
                .hover(|style| style.background(ColorToken::FillHover))
                .pressed(|style| style.background(ColorToken::FillPressed))
        }))
}

#[ui]
pub fn grouped_card(id: &str, heading: &str, rows: impl IntoIterator<Item = El>) -> El {
    let content = vstack()
        .test_id(format!("{id}-content"))
        .align(Align::Stretch)
        .shape(Shape::Concentric)
        .clipped()
        .material(Material::Surface)
        .foreground(ColorToken::Label)
        .cursor(CHROME_CURSOR)
        .children(rows.into_iter().enumerate().flat_map(|(index, row)| {
            (index > 0)
                .then(|| grouped_rule(&format!("{id}-rule-{index}")))
                .into_iter()
                .chain([row])
        }));
    vstack()
        .test_id(id.to_owned())
        .align(Align::Stretch)
        .spacing(SPACE_6)
        .child((
            text(heading.to_owned())
                .test_id(format!("{id}-heading"))
                .semantic_role(SemanticRole::Heading)
                .font(Font::Subheadline)
                .font_weight(Weight::Semibold)
                .foreground(ColorToken::LabelSecondary)
                .padding(Edges::horizontal(SPACE_4))
                .select_none(),
            content,
        ))
}

#[ui]
fn grouped_rule(id: &str) -> El {
    hstack()
        .test_id(id.to_owned())
        .height(SPACE_2)
        .fixed()
        .padding(Edges::horizontal(SPACE_16))
        .child(
            hstack()
                .background(GROUPED_RULE)
                .width(fraction(1.0))
                .height(SPACE_2),
        )
        .decorative()
}

#[ui]
pub fn grouped_row(id: &str, title: &str, detail: Option<&str>, control: El) -> El {
    let mut description = vstack()
        .test_id(format!("{id}-description"))
        .spacing(SPACE_2)
        .expand()
        .child(
            text(title.to_owned())
                .test_id(format!("{id}-title"))
                .font(Font::Body)
                .select_none(),
        );
    if let Some(detail) = detail {
        description = description.child(
            text(detail.to_owned())
                .test_id(format!("{id}-detail"))
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary)
                .select_none(),
        );
    }
    hstack()
        .test_id(id.to_owned())
        .min_height(GROUPED_ROW_HEIGHT)
        .spacing(SPACE_12)
        .align(Align::Center)
        .padding(Edges::horizontal(SPACE_16))
        .padding(Edges::vertical(SPACE_8))
        .cursor(CHROME_CURSOR)
        .child((description, control.fixed()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FloatingMaterial {
    Regular,
    Thick,
}

#[ui]
pub fn floating_panel(id: &str, theme: DesignTheme, material: FloatingMaterial, body: El) -> El {
    let floating = match (theme.style, material) {
        (InterfaceStyle::Glass, FloatingMaterial::Regular) => Material::GlassRegular,
        (InterfaceStyle::Glass, FloatingMaterial::Thick) => Material::GlassThick,
        (InterfaceStyle::Classic, _) => Material::Elevated,
    };
    let panel = vstack()
        .test_id(id.to_owned())
        .align(Align::Stretch)
        .shape(Shape::Concentric)
        .material(floating)
        .shadow(Z2)
        .cursor(CHROME_CURSOR)
        .foreground(ColorToken::Label)
        .child(body);
    if theme.style == InterfaceStyle::Classic && !theme.is_dark() {
        panel.background(ColorToken::Surface)
    } else {
        panel
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GapAxis {
    /// A vertical gap changes the widths of neighbouring panes.
    Vertical,
    /// A horizontal gap changes the heights of neighbouring panes.
    Horizontal,
}

/// The handler receives incremental logical-pixel movement on either axis.
#[ui]
pub fn hover_gap_handle(
    id: &str,
    axis: GapAxis,
    on_resize: impl Fn(&mut WriteCx<'_>, f32) + 'static,
) -> El {
    let displacement = Cell::new(0.0_f32);
    let on_resize = Rc::new(on_resize);
    let (label, cursor) = match axis {
        GapAxis::Vertical => ("Resize pane widths", COLUMN_RESIZE_CURSOR),
        GapAxis::Horizontal => ("Resize pane heights", ROW_RESIZE_CURSOR),
    };
    let handle = vstack()
        .test_id(id.to_owned())
        .semantic_role(SemanticRole::Splitter)
        .label(label)
        .cursor(cursor)
        .focusable()
        .fixed()
        .select_none()
        .hover(|style| style.background(ColorToken::FillHover))
        .focus_visible(|style| style.background(ColorToken::FillSelected))
        .on_drag({
            let on_resize = on_resize.clone();
            move |write, drag| {
                if drag.phase == DragPhase::Start {
                    displacement.set(0.0);
                }
                let total = if drag.phase == DragPhase::Cancel {
                    0.0
                } else {
                    match axis {
                        GapAxis::Vertical => drag.displacement.x,
                        GapAxis::Horizontal => drag.displacement.y,
                    }
                };
                let delta = total - displacement.replace(total);
                if delta != 0.0 {
                    on_resize(write, delta);
                }
            }
        })
        .on_key(move |write, event| {
            let step = match (axis, event.key) {
                (GapAxis::Vertical, Key::Left) | (GapAxis::Horizontal, Key::Up) => -SPACE_8,
                (GapAxis::Vertical, Key::Right) | (GapAxis::Horizontal, Key::Down) => SPACE_8,
                _ => return false,
            };
            on_resize(write, step as f32);
            true
        });
    match axis {
        GapAxis::Vertical => handle.width(PANE_GAP).align_self(AlignItems::Stretch),
        GapAxis::Horizontal => handle.height(PANE_GAP).align_self(AlignItems::Stretch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::{
        model::input::{InteractionEvent, PointerId},
        runtime::Input,
    };
    use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};
    use octara_kit::icons::{CHAT_DOTS, TERMINAL};

    #[test]
    fn pane_actions_are_named_and_mount_only_while_focused_or_hovered() {
        let performed = Rc::new(Cell::new(None));
        let observed = performed.clone();
        let theme = DesignTheme::default();
        let definition = WindowDefinition::new(WindowOptions::default(), move |cx| {
            let eager = PaneFrame {
                focused: true,
                ..PaneFrame::new("Conversation", CHAT_DOTS)
            };
            let quiet = PaneFrame::new("Terminal", TERMINAL);
            let eager = pane_frame(cx, "eager", theme, eager, text("Thread"), {
                let performed = performed.clone();
                move |_, action| performed.set(Some(action))
            });
            let quiet = pane_frame(cx, "quiet", theme, quiet, text("Shell"), |_, _| {});
            hstack()
                .spacing(PANE_GAP)
                .child((eager.width(244).height(120), quiet.width(244).height(120)))
        })
        .theme_with(move |_| theme.octara_theme());
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(AppDefinition::new().window(definition))
            .unwrap()[0];
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [root] = tree.test_ids("eager") else {
            panic!("expected one focused pane")
        };
        assert_eq!(tree.visual(*root).radius, [PANE_RADIUS as f32; 4]);
        for action in PaneAction::ALL {
            let (suffix, _, _) = action.presentation();
            assert_eq!(tree.test_ids(&format!("eager-{suffix}")).len(), 1);
            assert!(tree.test_ids(&format!("quiet-{suffix}")).is_empty());
        }
        let [node] = tree.test_ids("eager-split-right") else {
            panic!("expected one Split right button")
        };
        let target = tree.guard(*node);
        assert!(
            driver
                .execute(AgentRequest::new(
                    Some(window),
                    AgentCommand::Act {
                        target,
                        action: AgentAction::Semantic {
                            action: SemanticAction::Activate,
                        },
                    },
                ))
                .ok
        );
        assert_eq!(observed.get(), Some(PaneAction::SplitRight));
        driver
            .dispatch(
                window,
                Input::Interaction(InteractionEvent::PointerMove {
                    id: PointerId(1),
                    pos: Point::new(280.0, 16.0),
                    mods: Modifiers::default(),
                }),
            )
            .unwrap();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        for action in PaneAction::ALL {
            let (suffix, _, _) = action.presentation();
            assert_eq!(tree.test_ids(&format!("quiet-{suffix}")).len(), 1);
        }
    }
}
