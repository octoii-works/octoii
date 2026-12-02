//! Shared navigation controls for workbench and Settings pages.

use octara::prelude::*;
use octara_icons as icons;

#[derive(Clone, Copy)]
pub enum HistoryDirection {
    Back,
    Forward,
}

impl HistoryDirection {
    pub fn available<R: Clone + 'static>(self, nav: Navigator<R>, r: &mut ReadCx<'_>) -> bool {
        match self {
            Self::Back => nav.can_go_back(r),
            Self::Forward => nav.can_go_forward(r),
        }
    }

    pub fn go<R: Clone + 'static>(self, nav: Navigator<R>, w: &mut WriteCx<'_>) -> bool {
        match self {
            Self::Back => nav.pop(w),
            Self::Forward => nav.go(w, 1),
        }
    }
}

#[ui]
pub fn history_controls<R: Clone + 'static>(
    prefix: &'static str,
    nav: Navigator<R>,
    activate: impl Fn(&mut WriteCx<'_>, HistoryDirection) + Copy + 'static,
) -> El {
    row()
        .role(Role::Navigation)
        .label("Navigation history")
        .shrink(0.0)
        .gap(2.0)
        .children([
            history_button(nav, HistoryDirection::Back, activate).test_id(format!("{prefix}-back")),
            history_button(nav, HistoryDirection::Forward, activate)
                .test_id(format!("{prefix}-forward")),
        ])
}

pub fn history_button<R: Clone + 'static>(
    nav: Navigator<R>,
    direction: HistoryDirection,
    activate: impl Fn(&mut WriteCx<'_>, HistoryDirection) + 'static,
) -> El {
    let (glyph, label) = match direction {
        HistoryDirection::Back => (icons::CARET_LEFT, "Back"),
        HistoryDirection::Forward => (icons::CARET_RIGHT, "Forward"),
    };
    crate::design::primitives::IconAction::ghost(glyph, label)
        .size(26.0)
        .build()
        .disabled(move |r: &mut ReadCx<'_>| !direction.available(nav, r))
        .preserve_focus_on_press()
        .on_press(move |w| activate(w, direction))
}
