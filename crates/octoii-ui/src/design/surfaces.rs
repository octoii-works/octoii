//! Window panes, grouped settings and floating surfaces.

use std::{cell::Cell, rc::Rc};

use octara::prelude::*;
use octara_kit::icons::{
    ARROW_SQUARE_OUT, ARROWS_OUT_SIMPLE, COLUMNS_PLUS_RIGHT, ROWS_PLUS_BOTTOM, X,
};

use super::{
    controls::action_target,
    icons::{IconState, PhosphorIcon, icon},
    theme::{CARD_BORDER, DesignTheme, GROUPED_RULE, InterfaceStyle},
    tokens::*,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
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

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct PaneChrome {
    pub focused: bool,
    pub density: PaneDensity,
    pub material: PaneMaterial,
    pub header: PaneHeader,
    pub style: InterfaceStyle,
    pub leading_inset: f32,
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
    let chrome = PaneChrome {
        focused: pane.focused,
        density: pane.density,
        material: pane.material,
        header: pane.header,
        style: theme.style,
        leading_inset: 0.,
    };
    pane_frame_with(cx, id, pane, body, move |_| chrome, None, None, on_action)
}

type PaneFocus = Box<dyn Fn(&mut WriteCx<'_>)>;

#[ui]
#[allow(clippy::too_many_arguments)]
pub(crate) fn pane_frame_with(
    cx: &mut BuildCx<'_>,
    id: &str,
    pane: PaneFrame,
    body: El,
    chrome: impl FnMut(&mut ReadCx<'_>) -> PaneChrome + 'static,
    on_focus: Option<PaneFocus>,
    close_id: Option<String>,
    on_action: impl Fn(&mut WriteCx<'_>, PaneAction) + 'static,
) -> El {
    let chrome = cx.memo(chrome);
    let hovered = cx.signal(false);
    let active = move |r: &mut ReadCx<'_>| r.get(chrome).focused || r.get(hovered);
    let header = {
        let header_id = format!("{id}-header");
        let glyph_id = format!("{header_id}-glyph");
        let on_action = Rc::new(on_action);
        let frame_title = text(pane.title.clone())
            .test_id(format!("{header_id}-title"))
            .font(Font::Subheadline)
            .font_weight(Weight::Medium)
            .truncate()
            .select_none();
        let title = hstack()
            .align(Align::Center)
            .spacing(SPACE_6)
            .grow(1.)
            .min_width(0)
            .child(keyed(
                move |r| r.get(chrome).focused,
                move |_, focused| {
                    icon(
                        &glyph_id,
                        pane.icon,
                        if *focused {
                            IconState::Active
                        } else {
                            IconState::Idle
                        },
                        ICON_GLYPH,
                    )
                },
            ))
            .child(frame_title);
        let title = if let Some(focus) = on_focus {
            title
                .semantic_role(SemanticRole::Button)
                .label(pane.title.clone())
                .focusable()
                .on_tap(focus)
        } else {
            title
        };
        let actions_id = id.to_owned();
        hstack()
            .test_id(header_id)
            .fixed()
            .align(Align::Center)
            .spacing(SPACE_6)
            .padding(Edges::horizontal(SPACE_16))
            .cursor(CHROME_CURSOR)
            .select_none()
            .style_with(move |r, style| {
                let settings = r.get(chrome);
                let style = style
                    .height(settings.density.header_height())
                    .padding(Edges {
                        left: Some((settings.leading_inset.max(SPACE_16 as f32)).into()),
                        ..Edges::default()
                    })
                    .foreground(if active(r) {
                        ColorToken::Label
                    } else {
                        ColorToken::LabelSecondary
                    });
                if settings.header == PaneHeader::ShowOnHover {
                    style
                        .absolute()
                        .top(0)
                        .left(0)
                        .right(0)
                        .z_index(1)
                        .background(ColorToken::Surface)
                } else {
                    style
                }
            })
            .visible_when(move |r: &mut ReadCx<'_>| {
                r.get(chrome).header == PaneHeader::Quiet || active(r)
            })
            .child(title)
            .child(show(active, move |_| {
                pane_actions(&actions_id, close_id.as_deref(), on_action.clone())
                    .animation(Animation::fade(0.14))
                    .style_with(move |r, style| {
                        style.opacity(if r.get(hovered) { 1.0 } else { 0.0 })
                    })
                    .for_state(State::FOCUS_WITHIN, |s| s.opacity(1.0))
            }))
    };
    vstack()
        .test_id(id.to_owned())
        .semantic_role(SemanticRole::Region)
        .label(pane.title)
        .relative()
        .align(Align::Stretch)
        .shape(Shape::Concentric)
        .corner_radius(PANE_RADIUS)
        .clipped()
        .style_with(move |r, style| {
            let chrome = r.get(chrome);
            if chrome.style == InterfaceStyle::Glass && chrome.material == PaneMaterial::Glass {
                style.material(Material::GlassThin)
            } else {
                style
                    .material(Material::Surface)
                    .background(ColorToken::Surface.alpha(0.98))
            }
        })
        .shadow(Z0)
        .border(hairline())
        .border_color(CARD_BORDER)
        .foreground(ColorToken::Label)
        .cursor(CHROME_CURSOR)
        .on_hover(move |write, inside| write.set(hovered, inside))
        .child((header, body))
}

#[ui]
fn pane_actions(
    id: &str,
    close_id: Option<&str>,
    on_action: Rc<impl Fn(&mut WriteCx<'_>, PaneAction) + 'static>,
) -> El {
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
            let action_id = match (action, close_id) {
                (PaneAction::Close, Some(close_id)) => close_id.to_owned(),
                _ => format!("{id}-{suffix}"),
            };
            let button = hstack()
                .size(ICON_CONTROL)
                .fixed()
                .align(Align::Center)
                .distribute(Distribute::Center)
                .shape(Shape::Capsule)
                .foreground(ColorToken::LabelSecondary)
                .hover(|style| {
                    style
                        .background(ColorToken::FillHover)
                        .foreground(ColorToken::Label)
                })
                .pressed(|style| style.background(ColorToken::FillPressed))
                .child(icon(
                    &format!("{action_id}-glyph"),
                    glyph,
                    IconState::Idle,
                    ICON_GLYPH,
                ));
            action_target(&action_id, label, button, move |write| {
                on_action(write, action)
            })
        }))
}

#[ui]
pub fn grouped_card(id: &str, heading: &str, rows: impl IntoIterator<Item = El>) -> El {
    let content = vstack()
        .test_id(format!("{id}-content"))
        .align(Align::Stretch)
        .shape(Shape::Concentric)
        .corner_radius(PANE_RADIUS)
        .clipped()
        .background(ColorToken::Surface)
        .shadow(Z0)
        .border(hairline())
        .border_color(CARD_BORDER)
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
        .spacing(SPACE_8)
        .child((
            text(heading.to_owned())
                .test_id(format!("{id}-heading"))
                .semantic_role(SemanticRole::Heading)
                .font(Font::Subheadline)
                .font_weight(Weight::Semibold)
                .foreground(ColorToken::Label)
                .padding(Edges::horizontal(SPACE_4))
                .select_none(),
            content,
        ))
}

#[ui]
fn grouped_rule(id: &str) -> El {
    hstack()
        .test_id(id.to_owned())
        .height(hairline())
        .fixed()
        .padding(Edges::horizontal(SPACE_16))
        .child(
            hstack()
                .background(GROUPED_RULE)
                .width(fraction(1.0))
                .height(hairline()),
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
pub fn floating_panel(id: &str, style: InterfaceStyle, material: FloatingMaterial, body: El) -> El {
    let floating = match (style, material) {
        (InterfaceStyle::Glass, FloatingMaterial::Regular) => Material::GlassRegular,
        (InterfaceStyle::Glass, FloatingMaterial::Thick) => Material::GlassThick,
        (InterfaceStyle::Classic, _) => Material::Elevated,
    };
    let panel = vstack()
        .test_id(id.to_owned())
        .align(Align::Stretch)
        .shape(Shape::Concentric)
        .corner_radius(PANE_RADIUS)
        .clipped()
        .material(floating)
        .shadow(Z2)
        .border(hairline())
        .border_color(CARD_BORDER)
        .cursor(CHROME_CURSOR)
        .foreground(ColorToken::Label)
        .child(body);
    if style == InterfaceStyle::Classic {
        panel.when(StyleCondition::Light, |s| s.background(ColorToken::Surface))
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
    let displacement = Cell::new(0.);
    gap_control(id, axis, move |w, action| {
        let delta = match action {
            GapAction::Key(step) => step,
            GapAction::Drag(DragPhase::Start, total) => {
                displacement.set(total);
                total
            }
            GapAction::Drag(DragPhase::Cancel, _) => -displacement.replace(0.),
            GapAction::Drag(_, total) => total - displacement.replace(total),
        };
        if delta != 0. {
            on_resize(w, delta);
        }
    })
}

/// Applies total pointer displacement to the size recorded at drag start.
/// That reference stays valid when the authored resize setter clamps the size.
#[ui]
pub(crate) fn resizable_gap_handle(
    id: &str,
    axis: GapAxis,
    size: impl Fn(&mut WriteCx<'_>) -> f32 + 'static,
    resize: impl Fn(&mut WriteCx<'_>, f32) + 'static,
) -> El {
    let initial = Cell::new(None);
    gap_control(id, axis, move |w, action| {
        let target = match action {
            GapAction::Key(step) => size(w) + step,
            GapAction::Drag(DragPhase::Start, offset) => {
                let start = size(w);
                initial.set(Some(start));
                start + offset
            }
            GapAction::Drag(DragPhase::Cancel, _) => initial.take().unwrap_or_else(|| size(w)),
            GapAction::Drag(DragPhase::Move, offset) => {
                initial.get().unwrap_or_else(|| size(w)) + offset
            }
            GapAction::Drag(DragPhase::End, offset) => {
                initial.take().unwrap_or_else(|| size(w)) + offset
            }
        };
        if target.is_finite() {
            resize(w, target);
        }
    })
}

enum GapAction {
    Key(f32),
    Drag(DragPhase, f32),
}

#[ui]
fn gap_control(
    id: &str,
    axis: GapAxis,
    action: impl Fn(&mut WriteCx<'_>, GapAction) + 'static,
) -> El {
    let action = Rc::new(action);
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
            let action = action.clone();
            move |w, drag| {
                let offset = match axis {
                    GapAxis::Vertical => drag.displacement.x,
                    GapAxis::Horizontal => drag.displacement.y,
                };
                action(w, GapAction::Drag(drag.phase, offset));
            }
        })
        .on_key(move |write, event| {
            let step = match (axis, event.key) {
                (GapAxis::Vertical, Key::Left) | (GapAxis::Horizontal, Key::Up) => -SPACE_8,
                (GapAxis::Vertical, Key::Right) | (GapAxis::Horizontal, Key::Down) => SPACE_8,
                _ => return false,
            };
            action(write, GapAction::Key(step as f32));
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
