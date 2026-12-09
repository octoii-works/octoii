//! Native Settings sheet (`OverlayExt::sheet`) — foundation for Stage H4-4 Settings & Synced Home.

use std::sync::Arc;

use octara::prelude::*;
use octara_native::segmented;
use octara_ui::{ModalAction, OverlayExt};
use octoii_host::app::AppHost;

use crate::{
    design::theme::{ThemeMode, tokens},
    mobile::MobileState,
};

#[ui]
pub(crate) fn settings_sheet(
    _build: &mut BuildCx<'_>,
    _host: Arc<AppHost>,
    shell: MobileState,
) -> El {
    vstack()
        .position(Position::Absolute)
        .size(0.0)
        .sheet(shell.settings_open.into(), move |sheet| {
            sheet
                .test_id("settings-overlay")
                .title("Settings")
                .primary_action_config(
                    ModalAction::new("Done", move |w| w.set(shell.settings_open, false))
                        .test_id("settings-close"),
                )
                .content(move |build| {
                    let mode_binding = build.binding(
                        move |read| {
                            Some(match read.get(shell.theme_mode) {
                                ThemeMode::Auto => 0,
                                ThemeMode::Light => 1,
                                ThemeMode::Dark => 2,
                            })
                        },
                        move |write, idx| {
                            let next = match idx {
                                Some(1) => ThemeMode::Light,
                                Some(2) => ThemeMode::Dark,
                                _ => ThemeMode::Auto,
                            };
                            write.set(shell.theme_mode, next);
                        },
                    );
                    vstack()
                        .fill_width()
                        .spacing(16.0)
                        .child(
                            vstack()
                                .fill_width()
                                .spacing(6.0)
                                .child(
                                    text("Appearance")
                                        .font(Font::Caption)
                                        .font_weight(600)
                                        .foreground(ColorToken::LabelSecondary),
                                )
                                .child(
                                    hstack()
                                        .fill_width()
                                        .padding(Edges::all(14.0))
                                        .corner_radius(12.0)
                                        .background(tokens::CARD)
                                        .shadow(Elevation::Subtle)
                                        .align(Align::Center)
                                        .spacing(12.0)
                                        .child(
                                            vstack()
                                                .spacing(2.0)
                                                .grow(1.0)
                                                .child(
                                                    text("Theme · Quiet Instrument v1")
                                                        .font(Font::Subheadline)
                                                        .font_weight(500)
                                                        .foreground(ColorToken::Label),
                                                )
                                                .child(
                                                    text("Switch between Ice Merino and Abyssal Ink")
                                                        .font(Font::Caption)
                                                        .foreground(ColorToken::LabelSecondary),
                                                ),
                                        )
                                        .child(
                                            segmented(mode_binding, ["Auto", "Light", "Dark"])
                                                .test_id("settings-theme-segmented")
                                                .label("Theme")
                                                .build(build),
                                        ),
                                ),
                        )
                        .child(
                            text("Remote Hosts, Synced Home (MEMORY.md budget), and Security arrive in Stage H4-4.")
                                .font(Font::Caption)
                                .foreground(ColorToken::LabelTertiary),
                        )
                })
        })
}
