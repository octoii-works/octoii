//! Session navigation and visual settings selectors.

use octara::prelude::*;
use octara_kit::icons;

use super::{
    controls::{action_target, selection_reader},
    icons::{BadgeTone, IconState, PhosphorIcon, badge, badge_gradient, icon},
    theme::{BADGE_FOREGROUND, DesignTheme, GLASS_RIM, InterfaceStyle, Palette, SETTINGS_CARD},
    tokens::{BADGE_RADIUS, ICON_SLOT, MOBILE_CONTROL_HEIGHT, PANE_RADIUS, SPACE_16, STATUS_DOT},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeckLayout {
    Single,
    SideBySide,
    Stacked,
    Three,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeckStatus {
    Blocked,
    Working,
    Error,
    Done,
}

impl DeckStatus {
    fn color(self) -> ColorToken {
        match self {
            Self::Blocked => ColorToken::Warning,
            Self::Working => ColorToken::Accent,
            Self::Error => ColorToken::Danger,
            Self::Done => ColorToken::Success,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Blocked => "Blocked",
            Self::Working => "Working",
            Self::Error => "Error",
            Self::Done => "Done",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DaemonStatus {
    Running,
    Locked,
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VisualPreview {
    Auto,
    Light,
    Dark,
    Classic,
    Glass,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThemeSwatch {
    pub background: Color,
    pub foreground: Color,
    pub accent: Color,
    pub palette: [Color; 8],
}

#[ui]
pub fn card_deck_icon(id: &str, deck: DeckLayout, status: Option<DeckStatus>) -> El {
    let panes: &[(i32, i32, i32, i32)] = match deck {
        DeckLayout::Single => &[(3, 3, 14, 14)],
        DeckLayout::SideBySide => &[(3, 3, 6, 14), (10, 3, 7, 14)],
        DeckLayout::Stacked => &[(3, 3, 14, 6), (3, 10, 14, 7)],
        DeckLayout::Three => &[(3, 3, 6, 14), (10, 3, 7, 6), (10, 10, 7, 7)],
    };
    hstack()
        .test_id(id.to_owned())
        .relative()
        .size(ICON_SLOT)
        .shrink(0.)
        .shape(Shape::Concentric)
        .corner_radius(5)
        .background(ColorToken::Surface.alpha(0.75))
        .ring(1)
        .ring_color(GLASS_RIM)
        .children(
            panes
                .iter()
                .enumerate()
                .map(|(index, &(x, y, width, height))| {
                    deck_pane(
                        &format!("{id}-pane-{index}"),
                        x,
                        y,
                        width,
                        height,
                        index == 0,
                    )
                }),
        )
        .child(status.map(|status| {
            status_dot(&format!("{id}-status"), status.color())
                .absolute()
                .top(0)
                .right(0)
        }))
        .decorative()
}

#[ui]
fn deck_pane(id: &str, left: i32, top: i32, width: i32, height: i32, first: bool) -> El {
    hstack()
        .test_id(id.to_owned())
        .absolute()
        .left(left)
        .top(top)
        .width(width)
        .height(height)
        .shape(Shape::Concentric)
        .corner_radius(2)
        .background(if first {
            ColorToken::Label.alpha(0.32)
        } else {
            ColorToken::Label.alpha(0.15)
        })
}

#[ui]
fn status_dot(id: &str, status: ColorToken) -> El {
    hstack()
        .test_id(id.to_owned())
        .size(STATUS_DOT)
        .shape(Shape::Circle)
        .background(status)
        .decorative()
        .pointer_events_none()
}

#[ui]
pub fn pill_row(
    id: &str,
    label: &str,
    deck: DeckLayout,
    status: Option<DeckStatus>,
    count: Option<u32>,
    selected: impl IntoProp<bool>,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let row = hstack()
        .fill_width()
        .min_width(0)
        .min_height(36)
        .padding(Edges::xy(SPACE_16, 4))
        .align(Align::Center)
        .spacing(8)
        .child(card_deck_icon(&format!("{id}-deck"), deck, status))
        .child(
            text(label.to_owned())
                .test_id(format!("{id}-title"))
                .font(Font::Subheadline)
                .truncate()
                .min_width(0)
                .grow(1.)
                .decorative(),
        )
        .child(count.map(|count| {
            text(count.to_string())
                .font(Font::Caption)
                .style(StyleProp::TabularNums(true))
                .foreground(ColorToken::LabelSecondary)
                .decorative()
        }));
    let row = navigation_target(id, label, row, selected, activate);
    match (status, count) {
        (Some(status), Some(count)) => {
            row.description(format!("{} · {count} processes", status.label()))
        }
        (Some(status), None) => row.description(status.label()),
        (None, Some(count)) => row.description(format!("{count} processes")),
        (None, None) => row,
    }
}

#[ui]
pub fn session_capsule(
    id: &str,
    label: &str,
    deck: DeckLayout,
    status: Option<DeckStatus>,
    selected: impl IntoProp<bool>,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let row = hstack()
        .min_height(32)
        .min_width(0)
        .max_width(264)
        .padding(Edges::xy(10, 4))
        .align(Align::Center)
        .spacing(6)
        .child(card_deck_icon(&format!("{id}-deck"), deck, status))
        .child(
            text(label.to_owned())
                .test_id(format!("{id}-title"))
                .font(Font::Subheadline)
                .min_width(0)
                .truncate()
                .decorative(),
        );
    let button = navigation_target(id, label, row, selected, activate);
    if let Some(status) = status {
        button.description(status.label())
    } else {
        button
    }
}

#[ui]
pub fn daemon_status_card(
    id: &str,
    status: DaemonStatus,
    detail: &str,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let (state, color) = match status {
        DaemonStatus::Running => ("Running", ColorToken::Success),
        DaemonStatus::Locked => ("Locked", ColorToken::Warning),
        DaemonStatus::Stopped => ("Stopped", ColorToken::LabelTertiary),
    };
    let detail = if detail.is_empty() {
        match status {
            DaemonStatus::Running => "Running · Unlocked".to_owned(),
            _ => state.to_owned(),
        }
    } else {
        format!("{state} · {detail}")
    };
    let body = hstack()
        .fill_width()
        .min_width(0)
        .min_height(58)
        .padding(Edges::xy(12, 8))
        .spacing(10)
        .align(Align::Center)
        .shape(Shape::Concentric)
        .corner_radius(PANE_RADIUS)
        .background(SETTINGS_CARD)
        .border(1)
        .border_color(GLASS_RIM)
        .hover(|p| p.background(ColorToken::FillHover))
        .pressed(|p| p.background(ColorToken::FillPressed))
        .child(
            hstack()
                .size(ICON_SLOT)
                .shrink(0.)
                .relative()
                .child(badge(
                    &format!("{id}-badge"),
                    icons::HARD_DRIVES,
                    BadgeTone::Blue,
                ))
                .child(
                    status_dot(&format!("{id}-status"), color)
                        .absolute()
                        .top(0)
                        .right(0),
                ),
        )
        .child(
            vstack()
                .grow(1.)
                .min_width(0)
                .spacing(2)
                .child(
                    text("Octoii Daemon")
                        .font(Font::Headline)
                        .truncate()
                        .decorative(),
                )
                .child(
                    text(detail.clone())
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary)
                        .truncate()
                        .decorative(),
                ),
        )
        .child(
            icon(
                &format!("{id}-disclosure"),
                icons::CARET_RIGHT,
                IconState::Idle,
                12,
            )
            .foreground(ColorToken::LabelSecondary)
            .decorative(),
        );
    action_target(id, "Octoii Daemon", body, activate).description(detail)
}

#[ui]
pub fn settings_nav_row(
    id: &str,
    label: &str,
    glyph: PhosphorIcon,
    tint: Color,
    selected: impl IntoProp<bool>,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let selected = selection_reader(selected);
    let glyph_id = format!("{id}-glyph");
    let badge = hstack()
        .test_id(format!("{id}-badge"))
        .size(ICON_SLOT)
        .shrink(0.)
        .align(Align::Center)
        .distribute(Distribute::Center)
        .shape(Shape::Concentric)
        .corner_radius(BADGE_RADIUS)
        .background(badge_gradient(tint))
        .foreground(BADGE_FOREGROUND)
        .child(keyed(selected.clone(), move |_, active| {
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
        }))
        .decorative();
    let row = hstack()
        .fill_width()
        .min_width(0)
        .min_height(36)
        .align(Align::Center)
        .spacing(8)
        .padding(Edges::xy(SPACE_16, 4))
        .child(badge)
        .child(
            text(label.to_owned())
                .test_id(format!("{id}-title"))
                .font(Font::Subheadline)
                .min_width(0)
                .truncate()
                .decorative(),
        );
    navigation_target(id, label, row, selected, activate)
}

#[ui]
fn navigation_target(
    id: &str,
    label: &str,
    row: El,
    selected: impl IntoProp<bool>,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    action_target(
        id,
        label,
        row.shape(Shape::Capsule)
            .hover(|p| p.background(ColorToken::FillHover))
            .for_state(State::SELECTED, |p| {
                p.background(ColorToken::FillSelected)
                    .ring(1)
                    .ring_color(GLASS_RIM)
            })
            .pressed(|p| p.background(ColorToken::FillPressed))
            .for_input_mode(InputMode::Touch, |p| p.min_height(MOBILE_CONTROL_HEIGHT)),
        move |w| {
            w.notify_module(HapticToken::Selection);
            activate(w);
        },
    )
    .selected(selected)
}

#[ui]
fn wallpaper_backdrop(id: &str, content: impl IntoView) -> El {
    hstack()
        .test_id(id.to_owned())
        .width(72)
        .height(48)
        .relative()
        .align(Align::Center)
        .distribute(Distribute::Center)
        .shape(Shape::Concentric)
        .corner_radius(10)
        .clipped()
        .background(
            linear_gradient(
                145.0,
                linear_color_stop(rgb(0x206df5), 0.0),
                linear_color_stop(rgb(0x0a255e), 1.0),
            )
            .in_space(GradientSpace::Oklch),
        )
        .child(
            hstack()
                .absolute()
                .left(-14)
                .top(12)
                .width(70)
                .height(44)
                .shape(Shape::Circle)
                .background(
                    linear_gradient(
                        120.0,
                        linear_color_stop(rgb(0x60a5fa).with_alpha(0.38), 0.0),
                        linear_color_stop(rgb(0x1d4ed8).with_alpha(0.05), 1.0),
                    )
                    .in_space(GradientSpace::Oklch),
                )
                .decorative(),
        )
        .child(
            hstack()
                .absolute()
                .right(-12)
                .top(-14)
                .width(60)
                .height(42)
                .shape(Shape::Circle)
                .background(rgb(0x38bdf8).with_alpha(0.24))
                .decorative(),
        )
        .child(content)
        .decorative()
}

#[ui]
pub fn visual_option_card(
    id: &str,
    label: &str,
    preview: VisualPreview,
    selected: impl IntoProp<bool>,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let picture = match preview {
        VisualPreview::Auto => {
            let light = preview_palette(ColorScheme::Light);
            let dark = preview_palette(ColorScheme::Dark);
            wallpaper_backdrop(
                &format!("{id}-preview"),
                hstack()
                    .width(48)
                    .height(32)
                    .shape(Shape::Concentric)
                    .corner_radius(6)
                    .border(1)
                    .border_color(Color::WHITE.with_alpha(0.28))
                    .clipped()
                    .child(mini_window(&format!("{id}-day"), light, 24, true))
                    .child(mini_window(&format!("{id}-night"), dark, 24, false)),
            )
        }
        VisualPreview::Light => wallpaper_backdrop(
            &format!("{id}-preview"),
            mini_window(
                &format!("{id}-window"),
                preview_palette(ColorScheme::Light),
                48,
                true,
            )
            .border(1)
            .border_color(Color::WHITE.with_alpha(0.45)),
        ),
        VisualPreview::Dark => wallpaper_backdrop(
            &format!("{id}-preview"),
            mini_window(
                &format!("{id}-window"),
                preview_palette(ColorScheme::Dark),
                48,
                true,
            )
            .border(1)
            .border_color(Color::WHITE.with_alpha(0.22)),
        ),
        VisualPreview::Classic | VisualPreview::Glass => {
            material_preview(&format!("{id}-preview"), preview == VisualPreview::Glass)
        }
    };
    preview_card(id, label, picture, selected, activate)
}

fn preview_palette(scheme: ColorScheme) -> Palette {
    DesignTheme::new(scheme, InterfaceStyle::Classic).palette()
}

#[ui]
fn mini_window(id: &str, palette: Palette, width: i32, show_lights: bool) -> El {
    let split = width < 36;
    vstack()
        .test_id(id.to_owned())
        .width(width)
        .height(32)
        .padding(4)
        .spacing(3)
        .shape(Shape::Concentric)
        .corner_radius(if split { 0 } else { 6 })
        .background(palette.l0)
        .child(
            hstack().height(4).spacing(2).children(
                show_lights
                    .then(|| {
                        [palette.danger, palette.warning, palette.success]
                            .into_iter()
                            .map(|color| swatch_dot(color, 3))
                    })
                    .into_iter()
                    .flatten(),
            ),
        )
        .child(
            vstack()
                .grow(1.)
                .min_height(0)
                .padding(3)
                .spacing(3)
                .shape(Shape::Concentric)
                .corner_radius(3)
                .background(palette.l1)
                .child(preview_mark(if split { 10 } else { 22 }, palette.selected))
                .child(preview_mark(if split { 7 } else { 15 }, palette.hover)),
        )
        .decorative()
}

#[ui]
fn preview_mark(width: i32, color: Color) -> El {
    hstack()
        .width(width)
        .height(2)
        .shape(Shape::Capsule)
        .background(color)
        .decorative()
}

#[ui]
fn material_preview(id: &str, glass: bool) -> El {
    let orb = if glass {
        hstack()
            .size(30)
            .shape(Shape::Circle)
            .border(1)
            .border_color(Color::WHITE.with_alpha(0.42))
            .backdrop_filter(BackdropFilter {
                radius: 10.0,
                tint: Color::WHITE.with_alpha(0.16),
                saturation: 1.75,
                highlight: 0.36,
                chromatic: 0.24,
                grain: 0.008,
                ..BackdropFilter::liquid_glass(10.0)
            })
            .decorative()
    } else {
        hstack()
            .size(30)
            .shape(Shape::Circle)
            .background(ColorToken::Surface)
            .border(1)
            .border_color(Color::WHITE.with_alpha(0.24))
            .decorative()
    };
    wallpaper_backdrop(id, orb)
}

#[ui]
pub fn theme_swatch_card(
    id: &str,
    label: &str,
    swatch: ThemeSwatch,
    selected: impl IntoProp<bool>,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let preview = vstack()
        .test_id(format!("{id}-preview"))
        .width(102)
        .height(62)
        .padding(8)
        .spacing(8)
        .shape(Shape::Concentric)
        .corner_radius(10)
        .background(swatch.background)
        .border(1)
        .border_color(swatch.foreground.with_alpha(0.12))
        .foreground(swatch.foreground)
        .child(
            hstack()
                .align(Align::Center)
                .spacing(6)
                .child(
                    text("Aa")
                        .font(Font::Headline)
                        .font_weight(Weight::Semibold),
                )
                .child(
                    text("~/")
                        .font(Font::Caption)
                        .foreground(swatch.foreground)
                        .padding(Edges::xy(5, 2))
                        .shape(Shape::Rounded(4.into()))
                        .background(swatch.foreground.with_alpha(0.13)),
                )
                .child(spacer())
                .child(
                    hstack()
                        .width(6)
                        .height(14)
                        .shape(Shape::Rounded(2.into()))
                        .background(swatch.accent)
                        .decorative(),
                ),
        )
        .child(
            hstack()
                .spacing(2)
                .children(swatch.palette.into_iter().map(|color| swatch_dot(color, 9))),
        )
        .decorative();
    preview_card(id, label, preview, selected, activate)
}

#[ui]
fn swatch_dot(color: Color, size: i32) -> El {
    hstack()
        .size(size)
        .shape(Shape::Circle)
        .background(color)
        .decorative()
}

#[ui]
fn preview_card(
    id: &str,
    label: &str,
    preview: El,
    selected: impl IntoProp<bool>,
    activate: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let is_selected = selection_reader(selected);
    let label_selected = is_selected.clone();
    let ring_selected = is_selected.clone();
    let frame = hstack()
        .padding(2)
        .shape(Shape::Concentric)
        .corner_radius(12)
        .border(2)
        .style_with(move |r, style| {
            let color: ColorValue = if ring_selected(r) {
                ColorToken::Accent.into()
            } else {
                Color::TRANSPARENT.into()
            };
            style.border_color(color)
        })
        .child(preview);
    let body = vstack().spacing(4).align(Align::Center).child(frame).child(
        text(label.to_owned())
            .font(Font::Caption)
            .style_with(move |r, style| {
                if label_selected(r) {
                    style
                        .foreground(ColorToken::Label)
                        .font_weight(Weight::Semibold)
                } else {
                    style.foreground(ColorToken::LabelSecondary)
                }
            })
            .decorative(),
    );
    action_target(id, label, body, move |w| {
        w.notify_module(HapticToken::Selection);
        activate(w);
    })
    .selected(is_selected)
}

#[cfg(test)]
mod tests {
    use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

    use super::*;

    #[test]
    fn sidebar_status_keeps_the_icon_slot_and_title_axis_fixed() {
        let app =
            AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), |_| {
                vstack()
                    .width(228)
                    .child(pill_row(
                        "recent",
                        "Documentation",
                        DeckLayout::Three,
                        Some(DeckStatus::Blocked),
                        Some(3),
                        true,
                        |_| {},
                    ))
                    .child(pill_row(
                        "idle",
                        "Changelog",
                        DeckLayout::Single,
                        None,
                        None,
                        false,
                        |_| {},
                    ))
            }));
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(app).unwrap()[0];
        let runtime = driver.app().runtime().window(window).unwrap();
        let rect = |key: &str| {
            runtime
                .geometry(runtime.tree().test_ids(key)[0])
                .unwrap()
                .rect
        };
        let deck = rect("recent-deck");
        let sibling = rect("idle-deck");
        let dot = rect("recent-deck-status");
        assert_eq!((deck.w, deck.h), (20., 20.));
        assert_eq!(deck.x, rect("recent").x + 16.);
        assert_eq!(deck.x, sibling.x);
        assert_eq!((dot.x, dot.y, dot.w, dot.h), (deck.w - 6., 0., 6., 6.));
        assert_eq!(rect("recent-title").x, rect("idle-title").x);
        let audit = driver.execute(AgentRequest::new(Some(window), AgentCommand::Audit));
        assert!(
            audit.ok && audit.findings.as_ref().is_some_and(Vec::is_empty),
            "{audit:?}"
        );
    }

    #[test]
    fn visual_options_and_swatches_are_named_selectable_controls() {
        let app =
            AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), |b| {
                let current = b.signal(VisualPreview::Auto);
                let saved = b.signal(false);
                let palette = preview_palette(ColorScheme::Light);
                let ansi = DesignTheme::new(ColorScheme::Light, InterfaceStyle::Classic).ansi();
                let swatch = ThemeSwatch {
                    background: palette.l1,
                    foreground: palette.text,
                    accent: palette.accent,
                    palette: std::array::from_fn(|index| ansi[index]),
                };
                vstack()
                    .width(248)
                    .spacing(8)
                    .child(visual_option_card(
                        "appearance",
                        "Glass",
                        VisualPreview::Glass,
                        move |r: &mut ReadCx<'_>| r.get(current) == VisualPreview::Glass,
                        move |w| w.set(current, VisualPreview::Glass),
                    ))
                    .child(theme_swatch_card(
                        "theme",
                        "Light mode",
                        swatch,
                        saved,
                        move |w| w.set(saved, true),
                    ))
                    .child(
                        text(move |r: &mut ReadCx<'_>| {
                            format!("{:?}:{}", r.get(current), r.get(saved))
                        })
                        .test_id("choice"),
                    )
            }));
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(app).unwrap()[0];
        for (id, label) in [("appearance", "Glass"), ("theme", "Light mode")] {
            let tree = driver.app().runtime().window(window).unwrap().tree();
            let node = tree.test_ids(id)[0];
            assert_eq!(tree.semantics(node).unwrap().label.as_deref(), Some(label));
            let target = tree.guard(node);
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
        }
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert_eq!(
            tree.text(tree.test_ids("choice")[0]).unwrap().text.as_ref(),
            "Glass:true"
        );
        let audit = driver.execute(AgentRequest::new(Some(window), AgentCommand::Audit));
        assert!(
            audit.ok && audit.findings.as_ref().is_some_and(Vec::is_empty),
            "{audit:?}"
        );
    }
}
