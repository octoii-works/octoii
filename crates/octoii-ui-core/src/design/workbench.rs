//! Shared presentation for the native workbench and a terminal backend.

use octara::prelude::*;
use octara_icons::{self as icons, LucideIcon};

pub const HAIRLINE: ColorValue = ColorToken::Text.alpha(0.08);
pub const TINT: ColorValue = ColorToken::Text.alpha(0.03);

const ZERO: Length = Length::Px(0.0);
const ONE: Length = Length::Px(1.0);

static BORDER_NONE: CompiledStyle = CompiledStyle::new(
    [CompiledStyle::fingerprint("workbench no border"), 0, 0],
    &[
        StyleProp::BorderTop(ZERO),
        StyleProp::BorderRight(ZERO),
        StyleProp::BorderBottom(ZERO),
        StyleProp::BorderLeft(ZERO),
    ],
    &[],
    &[],
    &[],
);
static BORDER_HAIRLINE: CompiledStyle = CompiledStyle::new(
    [
        CompiledStyle::fingerprint("workbench hairline geometry"),
        CompiledStyle::fingerprint("workbench hairline ink"),
        0,
    ],
    &[
        StyleProp::BorderTop(ONE),
        StyleProp::BorderRight(ONE),
        StyleProp::BorderBottom(ONE),
        StyleProp::BorderLeft(ONE),
    ],
    &[StyleProp::StaticColor(ColorTarget::Border, &HAIRLINE)],
    &[],
    &[],
);
static BORDER_LEADING_RAIL: CompiledStyle = CompiledStyle::new(
    [
        CompiledStyle::fingerprint("workbench leading rail geometry"),
        CompiledStyle::fingerprint("workbench leading rail ink"),
        0,
    ],
    &[StyleProp::BorderStart(Length::Px(2.0))],
    &[StyleProp::StaticColor(ColorTarget::Border, &HAIRLINE)],
    &[],
    &[],
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Border {
    None,
    Hairline,
    LeadingRail,
}

impl Border {
    pub const fn style(self) -> &'static CompiledStyle {
        match self {
            Self::None => &BORDER_NONE,
            Self::Hairline => &BORDER_HAIRLINE,
            Self::LeadingRail => &BORDER_LEADING_RAIL,
        }
    }

    pub fn apply<C>(self, element: El<C>) -> El<C> {
        element.compiled_style(self.style())
    }
}

static TELEMETRY: CompiledStyle = CompiledStyle::new(
    [0, 0, CompiledStyle::fingerprint("workbench telemetry")],
    &[],
    &[],
    &[StyleProp::FontMono, StyleProp::TabularNums(true)],
    &[],
);

#[ui]
pub fn telemetry(value: impl IntoText) -> El {
    text(value).compiled_style(&TELEMETRY)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusGlyph {
    NeedsYou,
    Running,
    Settled,
    Failed,
    Unread,
}

impl StatusGlyph {
    pub const fn icon(self) -> LucideIcon {
        match self {
            Self::NeedsYou => icons::BELL_DOT,
            Self::Running => icons::CIRCLE_DASHED,
            Self::Settled => icons::CIRCLE_CHECK,
            Self::Failed => icons::CIRCLE_X,
            Self::Unread => icons::DOT,
        }
    }

    pub const fn terminal(self) -> char {
        match self {
            Self::NeedsYou => '!',
            Self::Running => '◌',
            Self::Settled => '✓',
            Self::Failed => '×',
            Self::Unread => '•',
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionGlyph {
    Sidebar,
    Panel,
    Settings,
    Account,
    Search,
    Add,
    Close,
    Expand,
    Collapse,
    Jump,
    Send,
    Stop,
    Archive,
    More,
}

impl ActionGlyph {
    pub const fn icon(self) -> LucideIcon {
        match self {
            Self::Sidebar => icons::PANEL_LEFT,
            Self::Panel => icons::PANEL_RIGHT,
            Self::Settings => icons::SETTINGS,
            Self::Account => icons::USER_ROUND,
            Self::Search => icons::SEARCH,
            Self::Add => icons::PLUS,
            Self::Close => icons::X,
            Self::Expand => icons::CHEVRON_RIGHT,
            Self::Collapse => icons::CHEVRON_DOWN,
            Self::Jump => icons::ARROW_DOWN,
            Self::Send => icons::SEND,
            Self::Stop => icons::SQUARE,
            Self::Archive => icons::ARCHIVE,
            Self::More => icons::ELLIPSIS,
        }
    }

    pub const fn terminal(self) -> char {
        match self {
            Self::Sidebar => '[',
            Self::Panel => ']',
            Self::Settings => '*',
            Self::Account => '@',
            Self::Search => '/',
            Self::Add => '+',
            Self::Close => '×',
            Self::Expand => '›',
            Self::Collapse => '⌄',
            Self::Jump => '↓',
            Self::Send => '→',
            Self::Stop => '■',
            Self::Archive => '▣',
            Self::More => '…',
        }
    }
}
