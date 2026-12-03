//! Real Apple Silicon Metal GPU showcase for Octoii's production Liquid Glass and Tactile components.
//!
//! Run on macOS:
//! ```sh
//! cargo run -p octoii-desktop --example gpu_showcase -- dark /tmp/octoii-gpu-showcase/dark.png
//! cargo run -p octoii-desktop --example gpu_showcase -- light /tmp/octoii-gpu-showcase/light.png
//! ```

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("gpu_showcase requires macOS Metal");
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{env, fs, path::PathBuf, time::Duration};

    use octara::prelude::*;
    use octara_host_native::{LaunchCapture, ShellConfig, run_app_with_config};
    use octoii_ui::{
        design::{
            feedback::{FeedbackTone, ToastBanner},
            gpu::{TactileSheen, apply_liquid_glass_pill, tactile_sheen_overlay},
            menus::{ActionMenu, ActionMenuItem},
            primitives::{ActionButton, PillRow},
            surfaces::PaneFrame,
        },
        theme::native_theme,
    };

    pub fn run() {
        octoii_desktop::register_native_gpu_passes();
        let mut args = env::args().skip(1);
        let mode = args.next().unwrap_or_else(|| "dark".into());
        let out_path = PathBuf::from(
            args.next()
                .unwrap_or_else(|| format!("/tmp/octoii-gpu-showcase/{mode}.png")),
        );
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).expect("create output directory");
        }
        let scheme = match mode.as_str() {
            "light" => ColorScheme::Light,
            _ => ColorScheme::Dark,
        };
        let theme = native_theme(scheme);

        let mut window = WindowOptions {
            presentation: WindowPresentation {
                title: format!("Octoii Metal GPU Showcase · {mode}").into(),
                theme,
                ..WindowPresentation::default()
            },
            ..WindowOptions::default()
        };
        window.viewport.size = Size::new(980.0, 640.0);

        let app = AppDefinition::new().window(WindowDefinition::new(window, move |_| {
            showcase_view(scheme)
        }));
        let config = ShellConfig {
            capture: Some(LaunchCapture {
                path: out_path,
                after: Duration::from_millis(250),
            }),
            exit_after_frames: Some(1),
            ..ShellConfig::default()
        };
        run_app_with_config(app, config).expect("run Metal GPU showcase");
    }

    fn showcase_view(scheme: ColorScheme) -> El {
        let badge = |tone: ColorToken, glyph: &'static str| {
            row()
                .position(Position::Relative)
                .size(28.0)
                .rounded_lg()
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .bg(tone)
                .shadow_sm()
                .child(tactile_sheen_overlay(
                    Radius::Token(RadiusToken::Lg),
                    TactileSheen::Squircle,
                ))
                .child(
                    text(glyph)
                        .text_xs()
                        .text_weight(700)
                        .text_color(ColorToken::AccentText),
                )
        };

        let action_menu = ActionMenu::new(vec![
            vec![
                ActionMenuItem::new("copy", "Copy selection", |_| {}).shortcut("⌘C"),
                ActionMenuItem::new("cite", "Cite in composer", |_| {}).shortcut("⇧⌘L"),
                ActionMenuItem::new("changes", "Open in Changes", |_| {}).shortcut("⌘D"),
            ],
            vec![
                ActionMenuItem::new("delete", "Delete thread", |_| {})
                    .shortcut("⌫")
                    .danger(),
            ],
        ]);

        let code_backdrop = col()
            .position(Position::Relative)
            .w(rel(1.0))
            .grow(1.0)
            .gap(8.0)
            .p(16.0)
            .rounded_xl()
            .bg(ColorToken::SurfaceElevated)
            .overflow_x(Overflow::Hidden)
            .overflow_y(Overflow::Hidden)
            .child(diff_line(
                "  41  pub fn connect(socket: &Path) -> Result<Stream> {",
                None,
            ))
            .child(diff_line(
                "- 42      let raw = UnixStream::connect(socket)?;",
                Some(ColorToken::Danger.alpha(0.32)),
            ))
            .child(diff_line(
                "+ 42      let raw = verify_peer_uid(UnixStream::connect(socket)?)?;",
                Some(ColorToken::Success.alpha(0.32)),
            ))
            .child(diff_line(
                "+ 43      let lease = scope.acquire_exec_lease(&raw).await?;",
                Some(ColorToken::Success.alpha(0.32)),
            ))
            .child(diff_line(
                "  44      // Production ActionMenu & ToastBanner on Liquid Glass",
                None,
            ))
            .child(diff_line(
                "  45      Ok(Stream::with_lease(raw, lease))",
                None,
            ))
            .child(diff_line("  46  }", None))
            .child(
                row()
                    .mt(12.0)
                    .gap(8.0)
                    .child(el().h(96.0).grow(1.0).rounded_lg().bg(ColorToken::Accent))
                    .child(el().h(96.0).grow(1.0).rounded_lg().bg(ColorToken::Warning))
                    .child(el().h(96.0).grow(1.0).rounded_lg().bg(ColorToken::Success))
                    .child(el().h(96.0).grow(1.0).rounded_lg().bg(ColorToken::Danger)),
            )
            .child(
                el().position(Position::Absolute)
                    .top(96.0)
                    .left(32.0)
                    .w(232.0)
                    .child(action_menu),
            )
            .child(
                apply_liquid_glass_pill(
                    row()
                        .position(Position::Absolute)
                        .top(26.0)
                        .right(28.0)
                        .h(32.0)
                        .px(14.0)
                        .gap(12.0)
                        .align(AlignItems::Center)
                        .rounded(Radius::Full)
                        .shadow_md(),
                )
                .child(
                    text("Cite")
                        .text_xs()
                        .text_weight(600)
                        .text_color(ColorToken::Text),
                )
                .child(
                    text("Copy")
                        .text_xs()
                        .text_weight(600)
                        .text_color(ColorToken::Text),
                ),
            )
            .child(
                el().position(Position::Absolute)
                    .bottom(118.0)
                    .right(28.0)
                    .child(
                        ToastBanner::new(FeedbackTone::Success, "Copied to clipboard")
                            .action("Undo", |_| {}),
                    ),
            );

        let left_pane = PaneFrame::new().padding_steps(4.0).child(
            col()
                .size(rel(1.0))
                .gap(12.0)
                .child(
                    text("1. Production Liquid Glass Overlays")
                        .text_sm()
                        .text_weight(600)
                        .text_color(ColorToken::Text),
                )
                .child(
                    text("FloatingSurface::overlay, ActionMenu & ToastBanner — theme-reactive translucent glass with CPU fallback.")
                        .text_xs()
                        .text_color(ColorToken::TextMuted),
                )
                .child(code_backdrop),
        );

        let right_pane = PaneFrame::new().padding_steps(4.0).child(
            col()
                .size(rel(1.0))
                .gap(18.0)
                .child(
                    text("2. Production Tactile Metal Primitives")
                        .text_sm()
                        .text_weight(600)
                        .text_color(ColorToken::Text),
                )
                .child(
                    col()
                        .gap(8.0)
                        .child(label("ActionButton (Primary · Subtle · Danger)"))
                        .child(
                            row()
                                .gap(10.0)
                                .align(AlignItems::Center)
                                .child(ActionButton::primary("Approve"))
                                .child(ActionButton::subtle("Cancel"))
                                .child(ActionButton::danger("Delete")),
                        ),
                )
                .child(
                    col()
                        .gap(8.0)
                        .child(label("Tactile Semantic Squircles"))
                        .child(
                            row()
                                .gap(12.0)
                                .child(badge(ColorToken::Warning, "A"))
                                .child(badge(ColorToken::Accent, "C"))
                                .child(badge(ColorToken::Success, ">_"))
                                .child(badge(ColorToken::Danger, "!")),
                        ),
                )
                .child(
                    col()
                        .gap(8.0)
                        .child(label("Production PillRow (Selected + Idle)"))
                        .child(
                            col()
                                .p(10.0)
                                .gap(4.0)
                                .rounded_xl()
                                .bg(ColorToken::Background)
                                .child(
                                    PillRow::new(
                                        text("Resident daemon UDS")
                                            .text_sm()
                                            .text_weight(500)
                                            .text_color(ColorToken::Text),
                                    )
                                    .inset_plumb(false)
                                    .selected(true)
                                    .leading(badge(ColorToken::Warning, "A")),
                                )
                                .child(
                                    PillRow::new(
                                        text("Sync watermark audit")
                                            .text_sm()
                                            .text_color(ColorToken::Text),
                                    )
                                    .inset_plumb(false)
                                    .leading(badge(ColorToken::Accent, "C")),
                                )
                                .child(
                                    PillRow::new(
                                        text("QuickJS sandbox timeout")
                                            .text_sm()
                                            .text_color(ColorToken::Text),
                                    )
                                    .inset_plumb(false)
                                    .leading(badge(ColorToken::Success, ">_")),
                                ),
                        ),
                ),
        );

        col()
            .size(rel(1.0))
            .p(16.0)
            .gap(12.0)
            .bg(ColorToken::Background)
            .child(
                row()
                    .w(rel(1.0))
                    .align(AlignItems::Center)
                    .justify(JustifyContent::SpaceBetween)
                    .child(
                        text("Octoii · Production Metal Components Verification")
                            .text_sm()
                            .text_weight(600)
                            .text_color(ColorToken::Text),
                    )
                    .child(
                        text(match scheme {
                            ColorScheme::Dark => "Metal · Dark",
                            ColorScheme::Light => "Metal · Light",
                        })
                        .text_xs()
                        .text_family(FontFamilyToken::Mono)
                        .text_color(ColorToken::TextMuted),
                    ),
            )
            .child(
                row()
                    .grow(1.0)
                    .min_h(0.0)
                    .gap(12.0)
                    .child(el().w(556.0).h(rel(1.0)).child(left_pane))
                    .child(el().grow(1.0).h(rel(1.0)).child(right_pane)),
            )
    }

    fn label(title: &'static str) -> El {
        text(title)
            .text_xs()
            .text_weight(500)
            .text_color(ColorToken::TextMuted)
    }

    fn diff_line(line: &'static str, tint: Option<ColorValue>) -> El {
        let mut r = row().w(rel(1.0)).px(8.0).py(4.0).rounded_sm();
        if let Some(bg) = tint {
            r = r.bg(bg);
        }
        r.child(
            text(line)
                .text_xs()
                .text_family(FontFamilyToken::Mono)
                .text_color(ColorToken::Text),
        )
    }
}
