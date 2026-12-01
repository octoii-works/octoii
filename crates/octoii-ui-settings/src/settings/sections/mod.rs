//! Settings sections split by domain.

mod extensions;
mod general;
mod interface;
mod models;
mod secrets;
mod workspaces;

use std::{fmt::Display, hash::Hash};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{Combobox, Select, choice_row, headless::Choice};
use octoii_ui_core::design::{menus::style_overlay_panel, primitives::ActionButton};

pub(super) use extensions::{mcp, skills};
pub(super) use general::{accounts, daemon, keybindings, launch_at_login, provider_diagnostics};
pub(super) use interface::interface_control;
pub(super) use models::model;
pub(super) use secrets::credentials;
pub use workspaces::{device_enrollment, revoke_device};
pub(super) use workspaces::{devices, workspace_markers, workspaces};

pub(super) fn section_title(title: &'static str) -> El {
    text(title)
        .role(Role::Heading)
        .level(3)
        .text_sm()
        .text_weight(600)
        .select_none()
}

pub(super) fn secondary_action(
    label: &'static str,
    click: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    ActionButton::subtle(label).on_press(click).build()
}

pub(super) fn frameless_field<C>(editor: El<C>) -> El<C> {
    editor
        .border(0.0)
        .bg(ColorToken::SurfaceElevated)
        .rounded_md()
        .when(State::FOCUS_WITHIN, |style| {
            style.bg(ColorToken::SurfaceSelected)
        })
}

pub(super) fn style_select<K: Clone + Eq + Hash + Display + 'static, T: 'static>(
    picker: Select<K, T>,
) -> Select<K, T> {
    picker
        .style_panel(style_overlay_panel)
        .style_row(|style| style.rounded_md())
}

pub(super) fn style_combobox<K: Clone + Eq + Hash + Display + 'static, T: 'static, E: 'static>(
    picker: Combobox<K, T, E>,
) -> Combobox<K, T, E> {
    picker
        .style_panel(style_overlay_panel)
        .style_editor(|style| style.border(0.0).bg(ColorToken::Surface).rounded_md())
        .style_row(|style| style.rounded_md())
}

pub(crate) fn choice_details(
    selected: Binding<Option<String>>,
) -> impl FnMut(&mut BuildCx<'_>, &String, RowSignal<Choice>) -> El + Clone + 'static {
    move |b, key, choice| {
        let selected_key = key.clone();
        let description = move |r: &mut ReadCx<'_>| {
            r.try_with(choice, |choice| choice.description.clone())
                .unwrap_or_default()
        };
        row()
            .align(AlignItems::Center)
            .gap_2()
            .description(description)
            .child(choice_row(b, key, choice).max_lines(1).grow(1.0))
            .child(
                text(description)
                    .max_w(rel(0.55))
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis)
                    .text_muted()
                    .text_xs()
                    .a11y_hidden(),
            )
            .child(row().w(13.0).shrink(0.0).child(show(
                move |r| r.with(selected, |key| key.as_ref() == Some(&selected_key)),
                |_| {
                    icon(icons::CHECK.into())
                        .size(13.0)
                        .text_color(ColorToken::Text)
                        .a11y_hidden()
                },
            )))
    }
}
