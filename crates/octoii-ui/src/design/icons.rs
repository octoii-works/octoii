//! Phosphor glyphs and the colored Settings badge.

use octara::prelude::*;
use octara_kit::icons::IconWeight;
pub use octara_kit::icons::PhosphorIcon;

use super::{
    theme::{BADGE_COLORS, BADGE_FOREGROUND},
    tokens::{BADGE_RADIUS, CHROME_CURSOR, ICON_SLOT, SPACE_2, SPACE_12},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconState {
    #[default]
    Idle,
    Active,
}

impl IconState {
    pub const fn weight(self) -> IconWeight {
        match self {
            Self::Idle => IconWeight::Regular,
            Self::Active => IconWeight::Fill,
        }
    }
}

#[repr(usize)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BadgeTone {
    Neutral,
    Violet,
    Indigo,
    Graphite,
    Blue,
    Green,
    Orange,
    Red,
}

impl BadgeTone {
    pub const fn token(self) -> ColorToken {
        BADGE_COLORS[self as usize].0
    }
}

#[ui]
pub fn icon(id: &str, glyph: PhosphorIcon, state: IconState, size: i32) -> El {
    let size = size.max(SPACE_2);
    octara::icon(glyph.weight(state.weight()))
        .test_id(id.to_owned())
        .size(size - size % 2)
        .fixed()
        .decorative()
        .select_none()
}

#[ui]
pub fn badge(id: &str, glyph: PhosphorIcon, tone: BadgeTone) -> El {
    hstack()
        .test_id(id.to_owned())
        .size(ICON_SLOT)
        .fixed()
        .align(Align::Center)
        .distribute(Distribute::Center)
        .shape(Shape::Rounded(BADGE_RADIUS.into()))
        .background(tone.token())
        .foreground(BADGE_FOREGROUND)
        .cursor(CHROME_CURSOR)
        .decorative()
        .select_none()
        .child(icon(
            &format!("{id}-glyph"),
            glyph,
            IconState::Active,
            SPACE_12,
        ))
}
