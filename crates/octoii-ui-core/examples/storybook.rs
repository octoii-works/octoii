//! Standalone Octara Storybook specimen renderer for `octoii-ui-core`.
//!
//! Renders four focused Light + Dark component boards via `octara_inspect::HeadlessDriver`
//! without starting a daemon or touching production binaries:
//!
//! ```sh
//! cargo run -p octoii-ui-core --example storybook -- /tmp/octoii-ui-gallery
//! ```

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use octara::{model::capture::CaptureSource, prelude::*};
use octara_inspect::{AgentCommand, AgentRequest, driver::HeadlessDriver};
use octara_kit::icons;
use octoii_ui_core::{
    design::{
        feedback::{FeedbackTone, InlineBanner, QuietEmptyState, ToastBanner, keycap},
        inputs::{
            FormRow, FormSection, FramelessInput, InlineStepper, SegmentedPill, ToggleSwitch,
        },
        menus::{ActionMenu, ActionMenuItem},
        primitives::{ActionButton, GhostTrigger, IconAction, Pill, PillRow},
        stream::{CardDeckIcon, DiffStat, LinearEntry, mono_meta},
        surfaces::{FloatingSurface, HoverGapHandle, PaneFocus, PaneFrame},
        tokens::PANE_GAP,
    },
    theme::{AppearanceMode, InterfaceStyle, ThemeSettings, native_theme},
};

const BOARD_WIDTH: f32 = 960.0;
const BOARD_HEIGHT: f32 = 640.0;

type BoardBuilder = fn(&mut BuildCx<'_>, ColorScheme) -> El;

fn main() {
    let out_dir = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/octoii-ui-gallery"));
    fs::create_dir_all(&out_dir).expect("create storybook output directory");

    let boards: [(&str, BoardBuilder); 4] = [
        ("01-surfaces", board_surfaces),
        ("02-primitives", board_primitives),
        ("03-inputs", board_inputs),
        ("04-stream-feedback", board_stream_feedback),
    ];

    let mut total_findings = 0usize;
    for (name, build) in boards {
        for (scheme, suffix) in [(ColorScheme::Light, "light"), (ColorScheme::Dark, "dark")] {
            let filename = format!("{name}-{suffix}.png");
            let path = out_dir.join(&filename);
            let findings = render_board(&path, scheme, move |b| build(b, scheme));
            total_findings += findings;
            println!("captured {} ({findings} audit findings)", path.display());
        }
    }
    println!(
        "storybook complete: 8 specimens written to {} ({total_findings} total audit findings)",
        out_dir.display()
    );
}

fn render_board(
    path: &Path,
    scheme: ColorScheme,
    build: impl FnOnce(&mut BuildCx<'_>) -> El + 'static,
) -> usize {
    let settings = ThemeSettings {
        interface_style: InterfaceStyle::Classic,
        ..ThemeSettings::default()
    };
    let theme = settings.theme(scheme);
    assert_eq!(
        theme.custom_color_names().count(),
        0,
        "zero custom color tokens invariant"
    );

    let mut window = WindowOptions {
        presentation: WindowPresentation {
            title: "Octoii Storybook".into(),
            theme: native_theme(scheme),
            ..WindowPresentation::default()
        },
        ..WindowOptions::default()
    };
    window.viewport.size = Size::new(BOARD_WIDTH, BOARD_HEIGHT);

    let app = AppDefinition::new().window(WindowDefinition::new(window, build));
    let mut driver = HeadlessDriver::default();
    #[cfg(target_os = "macos")]
    {
        let context = octara_render_metal::GpuContext::system_default_frame()
            .expect("open the direct Metal context");
        let capture = std::rc::Rc::new(std::cell::RefCell::new(
            octara_render_metal::MetalFrameSession::new(context)
                .expect("create offscreen Metal capture"),
        ));
        driver = driver.with_capture(octara_inspect::driver::PaintedCapture::new(
            move |frame, assets| {
                capture
                    .borrow_mut()
                    .capture(frame, assets)
                    .map_err(|error| error.to_string())
            },
        ));
    }
    let win = driver.launch(app).expect("launch headless storybook")[0];

    let settled = driver.app().runtime().now() + Duration::from_millis(200);
    driver.advance_to(settled).expect("advance frame");

    let audit = driver.execute(AgentRequest::new(Some(win), AgentCommand::Audit));
    assert!(audit.ok, "audit command failed: {audit:?}");
    let findings = audit.findings.unwrap_or_default();
    for finding in &findings {
        eprintln!(
            "  [audit] {} {:?}: {}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            finding.code,
            finding.message
        );
    }

    let receipt = driver.execute(AgentRequest::new(
        Some(win),
        AgentCommand::Capture {
            source: CaptureSource::Painted,
            settle_ms: 0,
        },
    ));
    assert!(receipt.ok, "capture command failed: {receipt:?}");
    let picture = receipt.capture.expect("painted capture").picture;
    write_rgba_png(
        path,
        picture.width(),
        picture.height(),
        &picture.into_rgba(),
    );
    findings.len()
}

fn specimen_shell(title: &'static str, scheme: ColorScheme, body: impl IntoView) -> El {
    let mode_label = match scheme {
        ColorScheme::Light => "Light",
        ColorScheme::Dark => "Dark",
    };
    col()
        .size(rel(1.0))
        .bg(ColorToken::Background)
        .p(12.0)
        .gap(10.0)
        .child(
            row()
                .w(rel(1.0))
                .h(24.0)
                .px(4.0)
                .align(AlignItems::Center)
                .justify(JustifyContent::SpaceBetween)
                .select_none()
                .child(
                    text(title)
                        .text_xs()
                        .text_weight(600)
                        .text_color(ColorToken::TextMuted),
                )
                .child(mono_meta(format!("Octoii Base Components · {mode_label}"))),
        )
        .child(el().grow(1.0).min_w(0.0).min_h(0.0).child(body))
}

fn section_label(label: &'static str) -> El {
    text(label)
        .text_xs()
        .text_weight(600)
        .text_color(ColorToken::TextMuted)
        .select_none()
}

fn swatch(label: &'static str, detail: &'static str, fill: ColorToken) -> El {
    row()
        .w(rel(1.0))
        .h(38.0)
        .px(12.0)
        .rounded_lg()
        .bg(fill)
        .align(AlignItems::Center)
        .justify(JustifyContent::SpaceBetween)
        .child(text(label).text_sm().text_color(ColorToken::Text))
        .child(mono_meta(detail))
}

// ---------------------------------------------------------------------------
// Board 1: Surfaces, Color Hierarchy & Diff Tints
// ---------------------------------------------------------------------------

fn board_surfaces(b: &mut BuildCx<'_>, scheme: ColorScheme) -> El {
    let (diff_add_bg, diff_del_bg, diff_add_hex, diff_del_hex) = match scheme {
        ColorScheme::Light => (rgb(0xCE_E0_CE), rgb(0xFF_D4_D0), "#CEE0CE", "#FFD4D0"),
        ColorScheme::Dark => (rgb(0x19_30_20), rgb(0x3E_23_26), "#193020", "#3E2326"),
    };

    let left_pane = PaneFrame::new()
        .focus(PaneFocus::Normal)
        .padding_steps(4.0)
        .child(
            col()
                .w(rel(1.0))
                .gap(12.0)
                .child(section_label("L1 PaneFrame (Normal) + L2 Surface Steps"))
                .child(swatch(
                    "L0 Background",
                    "Window / Sidebar",
                    ColorToken::Background,
                ))
                .child(swatch("L1 Surface", "Pane body", ColorToken::Surface))
                .child(swatch(
                    "L2 SurfaceElevated",
                    "Code / Input / Pill / Bubble",
                    ColorToken::SurfaceElevated,
                ))
                .child(swatch(
                    "L2 SurfaceHover",
                    "Hover state",
                    ColorToken::SurfaceHover,
                ))
                .child(swatch(
                    "L2 SurfaceSelected",
                    "Active pill / Toggle off",
                    ColorToken::SurfaceSelected,
                ))
                .child(swatch(
                    "L2 SurfacePressed",
                    "Pressed feedback",
                    ColorToken::SurfacePressed,
                ))
                .child(
                    col()
                        .w(rel(1.0))
                        .pt(6.0)
                        .gap(6.0)
                        .child(section_label("FloatingSurface::block()"))
                        .child(
                            FloatingSurface::block().padding_steps(3.0).child(
                                col()
                                    .gap(4.0)
                                    .child(
                                        text("Borderless elevated block")
                                            .text_sm()
                                            .text_weight(500)
                                            .text_color(ColorToken::Text),
                                    )
                                    .child(
                                        text("Zero 1 px outline, separated purely by sRGB tone.")
                                            .text_xs()
                                            .text_color(ColorToken::TextMuted),
                                    ),
                            ),
                        ),
                ),
        );

    let right_pane = PaneFrame::new()
        .focus(PaneFocus::Inactive)
        .padding_steps(4.0)
        .child(
            col()
                .w(rel(1.0))
                .gap(14.0)
                .child(section_label("L1 PaneFrame (Inactive Quiet Dim · No Blue Ring)"))
                .child(
                    FloatingSurface::overlay().padding_steps(3.0).child(
                        col()
                            .gap(4.0)
                            .child(
                                text("FloatingSurface::overlay()")
                                    .text_sm()
                                    .text_weight(500)
                                    .text_color(ColorToken::Text),
                            )
                            .child(
                                text("Popover / ActionMenu / Toast elevation with soft ShadowToken::Md.")
                                    .text_xs()
                                    .text_color(ColorToken::TextMuted),
                            ),
                    ),
                )
                .child(
                    col()
                        .w(rel(1.0))
                        .gap(6.0)
                        .child(section_label("Typography Hierarchy"))
                        .child(text("Text — Primary reading ink & titles").text_sm().text_color(ColorToken::Text))
                        .child(text("TextMuted — Secondary metadata & descriptions").text_sm().text_color(ColorToken::TextMuted))
                        .child(text("TextSubtle — Quiet timestamps & placeholders").text_sm().text_color(ColorToken::TextSubtle)),
                )
                .child(
                    col()
                        .w(rel(1.0))
                        .gap(8.0)
                        .child(section_label("Restrained Semantic Accents"))
                        .child(
                            row()
                                .gap(12.0)
                                .align(AlignItems::Center)
                                .child(semantic_chip("Accent", ColorToken::Accent))
                                .child(semantic_chip("Success", ColorToken::Success))
                                .child(semantic_chip("Warning", ColorToken::Warning))
                                .child(semantic_chip("Danger", ColorToken::Danger)),
                        ),
                )
                .child(
                    col()
                        .w(rel(1.0))
                        .gap(6.0)
                        .child(section_label("Rex-Calibrated Diff Surface Tints"))
                        .child(
                            col()
                                .w(rel(1.0))
                                .rounded_lg()
                                .overflow_x(Overflow::Hidden)
                                .bg(ColorToken::SurfaceElevated)
                                .py(4.0)
                                .child(diff_swatch_line(
                                    " ",
                                    "let socket = UnixStream::connect(path).await?;",
                                    Color::TRANSPARENT.into(),
                                    ColorToken::TextMuted,
                                ))
                                .child(diff_swatch_line(
                                    "-",
                                    &format!("Ok(socket)  // old ({diff_del_hex})"),
                                    diff_del_bg.into(),
                                    ColorToken::Danger,
                                ))
                                .child(diff_swatch_line(
                                    "+",
                                    &format!("verify_peer_uid(&socket)?;  // new ({diff_add_hex})"),
                                    diff_add_bg.into(),
                                    ColorToken::Success,
                                )),
                        ),
                ),
        );

    specimen_shell(
        "01 / Surfaces, Color Hierarchy & Diff Tints",
        scheme,
        row()
            .size(rel(1.0))
            .child(left_pane)
            .child(HoverGapHandle::vertical().gap(PANE_GAP).build(b))
            .child(right_pane),
    )
}

fn semantic_chip(label: &'static str, tone: ColorToken) -> El {
    row()
        .align(AlignItems::Center)
        .gap(6.0)
        .px(10.0)
        .py(6.0)
        .rounded(Radius::Full)
        .bg(ColorToken::SurfaceElevated)
        .child(el().size(8.0).rounded(Radius::Full).bg(tone))
        .child(text(label).text_xs().text_color(ColorToken::Text))
}

fn diff_swatch_line(
    prefix: &'static str,
    code: &str,
    bg: ColorValue,
    prefix_tone: ColorToken,
) -> El {
    row()
        .w(rel(1.0))
        .px(10.0)
        .py(4.0)
        .gap(8.0)
        .bg(bg)
        .align(AlignItems::Center)
        .child(
            text(prefix)
                .text_xs()
                .text_family(FontFamilyToken::Mono)
                .text_color(prefix_tone),
        )
        .child(
            text(code.to_owned())
                .text_xs()
                .text_family(FontFamilyToken::Mono)
                .text_color(ColorToken::Text)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis),
        )
}

// ---------------------------------------------------------------------------
// Board 2: Primitives, Pills, IconActions & Sidebar PillRows
// ---------------------------------------------------------------------------

fn board_primitives(_b: &mut BuildCx<'_>, scheme: ColorScheme) -> El {
    let l0_sidebar = col()
        .w(268.0)
        .h(rel(1.0))
        .shrink(0.0)
        .gap(8.0)
        .child(
            row()
                .w(rel(1.0))
                .px(8.0)
                .h(36.0)
                .align(AlignItems::Center)
                .justify(JustifyContent::SpaceBetween)
                .child(section_label("On L0 Background"))
                .child(
                    row()
                        .gap(4.0)
                        .child(IconAction::ghost(icons::SIDEBAR_SIMPLE, "Toggle sidebar"))
                        .child(IconAction::ghost(icons::NOTE_PENCIL, "New thread")),
                ),
        )
        .child(
            col()
                .w(rel(1.0))
                .gap(2.0)
                .child(
                    PillRow::new(
                        text("Resident daemon UDS")
                            .text_sm()
                            .text_weight(500)
                            .text_color(ColorToken::Text)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .selected(true)
                    .leading(
                        CardDeckIcon::new(icons::SPARKLE, 3)
                            .filled(true)
                            .squircle(ColorToken::Warning)
                            .badge(Some(ColorToken::Warning)),
                    )
                    .trailing(mono_meta("now")),
                )
                .child(
                    PillRow::new(
                        text("Sync watermark audit")
                            .text_sm()
                            .text_color(ColorToken::Text)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .leading(
                        CardDeckIcon::new(icons::CHAT_CIRCLE, 2)
                            .filled(true)
                            .squircle(ColorToken::Accent)
                            .badge(Some(ColorToken::Accent)),
                    )
                    .trailing(mono_meta("2m")),
                )
                .child(
                    PillRow::new(
                        text("QuickJS sandbox timeout")
                            .text_sm()
                            .text_color(ColorToken::Text)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .leading(
                        CardDeckIcon::new(icons::TERMINAL_WINDOW, 1)
                            .filled(true)
                            .squircle(ColorToken::Success)
                            .badge(Some(ColorToken::Danger)),
                    )
                    .trailing(mono_meta("12m")),
                )
                .child(
                    PillRow::new(
                        text("Unread review notes")
                            .text_sm()
                            .text_weight(600)
                            .text_color(ColorToken::Text)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .leading(
                        CardDeckIcon::new(icons::GIT_DIFF, 1)
                            .squircle(ColorToken::SurfaceSelected)
                            .tint(ColorToken::Text)
                            .badge(Some(ColorToken::Accent)),
                    )
                    .trailing(mono_meta("1h")),
                )
                .child(
                    PillRow::new(
                        text("Archived workspace")
                            .text_sm()
                            .text_color(ColorToken::Text)
                            .max_lines(1),
                    )
                    .disabled(true)
                    .leading(
                        CardDeckIcon::new(icons::FOLDER, 1)
                            .squircle(ColorToken::SurfaceSelected)
                            .tint(ColorToken::TextMuted),
                    )
                    .trailing(mono_meta("3d")),
                ),
        )
        .child(el().grow(1.0))
        .child(
            col()
                .px(8.0)
                .gap(8.0)
                .child(section_label("L0 Floating Circles & Footer Pill"))
                .child(
                    row()
                        .align(AlignItems::Center)
                        .gap(8.0)
                        .child(IconAction::floating_circle(icons::GEAR_SIX, "Settings"))
                        .child(IconAction::floating_circle(icons::SQUARES_FOUR, "Spaces"))
                        .child(
                            row()
                                .h(28.0)
                                .px(6.0)
                                .gap(2.0)
                                .align(AlignItems::Center)
                                .rounded(Radius::Full)
                                .border(0.0)
                                .shadow_sm()
                                .light(|s| s.bg(ColorToken::Surface))
                                .dark(|s| s.bg(ColorToken::SurfaceSelected))
                                .child(
                                    IconAction::ghost(icons::MAGNIFYING_GLASS, "Search")
                                        .size(24.0)
                                        .icon_size(14.0),
                                )
                                .child(
                                    IconAction::ghost(icons::SLIDERS_HORIZONTAL, "Filter")
                                        .size(24.0)
                                        .icon_size(14.0),
                                ),
                        ),
                ),
        );

    let l1_pane = PaneFrame::new().padding_steps(4.0).child(
        col()
            .w(rel(1.0))
            .gap(18.0)
            .child(
                col()
                    .gap(8.0)
                    .child(section_label("Pill (Chrome & InlineLink)"))
                    .child(
                        row()
                            .wrap(FlexWrap::Wrap)
                            .gap(8.0)
                            .align(AlignItems::Center)
                            .child(Pill::chrome("octoii · ui"))
                            .child(
                                Pill::chrome("Resident daemon UDS")
                                    .leading_icon(icons::CHAT_CIRCLE),
                            )
                            .child(
                                Pill::chrome("Changes")
                                    .leading_icon(icons::GIT_DIFF)
                                    .trailing_icon(icons::CARET_DOWN),
                            )
                            .child(
                                Pill::inline_link("src/theme.rs:42").leading_icon(icons::FILE_CODE),
                            )
                            .child(Pill::inline_link("IPC review").leading_icon(icons::GIT_DIFF)),
                    ),
            )
            .child(
                col()
                    .gap(8.0)
                    .child(section_label("ActionButton (Primary / Subtle / Danger)"))
                    .child(
                        row()
                            .gap(8.0)
                            .align(AlignItems::Center)
                            .child(ActionButton::primary("Allow once"))
                            .child(ActionButton::subtle("Cancel"))
                            .child(ActionButton::danger("Delete thread")),
                    ),
            )
            .child(
                col()
                    .gap(8.0)
                    .child(section_label("IconAction (Ghost & Circle on L1 Surface)"))
                    .child(
                        row()
                            .gap(8.0)
                            .align(AlignItems::Center)
                            .child(IconAction::ghost(icons::COPY, "Copy"))
                            .child(IconAction::ghost(icons::ARROW_COUNTER_CLOCKWISE, "Retry"))
                            .child(IconAction::ghost(
                                icons::SQUARE_SPLIT_HORIZONTAL,
                                "Toggle panel",
                            ))
                            .child(IconAction::ghost(icons::X, "Close"))
                            .child(el().w(12.0))
                            .child(IconAction::circle(icons::ARROW_UP, "Send"))
                            .child(IconAction::circle(icons::PLUS, "Attach"))
                            .child(IconAction::circle(icons::DOTS_THREE, "More")),
                    ),
            )
            .child(
                col()
                    .gap(8.0)
                    .child(section_label("GhostTrigger (Statusline & Inline Actions)"))
                    .child(
                        row()
                            .gap(12.0)
                            .align(AlignItems::Center)
                            .child(GhostTrigger::new("ui").mono())
                            .child(GhostTrigger::new("claude-sonnet-4").mono())
                            .child(GhostTrigger::new("high").mono())
                            .child(GhostTrigger::new("48.2k / 200k").mono())
                            .child(GhostTrigger::new("Open diff")),
                    ),
            )
            .child(
                col()
                    .gap(8.0)
                    .child(section_label(
                        "CardDeckIcon (1 / 2 / 3 Panes + Corner Status Badges)",
                    ))
                    .child(
                        row()
                            .gap(14.0)
                            .align(AlignItems::Center)
                            .child(deck_sample(
                                "1 pane",
                                CardDeckIcon::new(icons::CHAT_CIRCLE, 1),
                            ))
                            .child(deck_sample(
                                "2 panes",
                                CardDeckIcon::new(icons::CHAT_CIRCLE, 2),
                            ))
                            .child(deck_sample(
                                "3+ panes",
                                CardDeckIcon::new(icons::CHAT_CIRCLE, 3),
                            ))
                            .child(deck_sample(
                                "Waiting",
                                CardDeckIcon::new(icons::CHAT_CIRCLE, 2)
                                    .badge(Some(ColorToken::Warning)),
                            ))
                            .child(deck_sample(
                                "Running",
                                CardDeckIcon::new(icons::CHAT_CIRCLE, 1)
                                    .badge(Some(ColorToken::Accent)),
                            ))
                            .child(deck_sample(
                                "Failed",
                                CardDeckIcon::new(icons::TERMINAL, 1)
                                    .badge(Some(ColorToken::Danger)),
                            ))
                            .child(deck_sample(
                                "Unread",
                                CardDeckIcon::new(icons::CHAT_CIRCLE, 1)
                                    .badge(Some(ColorToken::TextSubtle)),
                            )),
                    ),
            ),
    );

    specimen_shell(
        "02 / Primitives, Pills, IconActions & Sidebar PillRows",
        scheme,
        row()
            .size(rel(1.0))
            .gap(8.0)
            .child(l0_sidebar)
            .child(l1_pane),
    )
}

fn deck_sample(label: &'static str, deck: CardDeckIcon) -> El {
    col()
        .align(AlignItems::Center)
        .gap(6.0)
        .px(10.0)
        .py(8.0)
        .rounded_lg()
        .bg(ColorToken::SurfaceElevated)
        .child(deck)
        .child(mono_meta(label))
}

// ---------------------------------------------------------------------------
// Board 3: Form Controls & Settings Rows
// ---------------------------------------------------------------------------

fn board_inputs(b: &mut BuildCx<'_>, scheme: ColorScheme) -> El {
    let toggle_off = b.signal(false);
    let toggle_on = b.signal(true);
    let style_mode = b.signal(InterfaceStyle::Glass);
    let appearance = b.signal(AppearanceMode::System);
    let ui_size = b.signal(16_i64);
    let content_size = b.signal(14_i64);
    let empty_input = b.signal(String::new());
    let filled_input = b.signal("octoii-ui-core".to_owned());
    let secret_input = b.signal("sk-ant-demo-token".to_owned());

    let top_matrix = row()
        .w(rel(1.0))
        .gap(16.0)
        .wrap(FlexWrap::Wrap)
        .align(AlignItems::Center)
        .child(
            col()
                .gap(6.0)
                .child(section_label("ToggleSwitch (Off / On)"))
                .child(
                    row()
                        .gap(12.0)
                        .align(AlignItems::Center)
                        .child(ToggleSwitch::new(toggle_off.into(), "Off switch"))
                        .child(ToggleSwitch::new(toggle_on.into(), "On switch")),
                ),
        )
        .child(
            col()
                .gap(6.0)
                .child(section_label("SegmentedPill (2 & 3 Options)"))
                .child(
                    row()
                        .gap(10.0)
                        .align(AlignItems::Center)
                        .child(
                            SegmentedPill::new(
                                "story-style",
                                "Interface style",
                                style_mode.into(),
                                [
                                    (InterfaceStyle::Glass, "Glass", "glass"),
                                    (InterfaceStyle::Classic, "Classic", "classic"),
                                ],
                            )
                            .build(b),
                        )
                        .child(
                            SegmentedPill::new(
                                "story-appearance",
                                "Appearance",
                                appearance.into(),
                                [
                                    (AppearanceMode::System, "System", "system"),
                                    (AppearanceMode::Light, "Light", "light"),
                                    (AppearanceMode::Dark, "Dark", "dark"),
                                ],
                            )
                            .build(b),
                        ),
                ),
        )
        .child(
            col()
                .gap(6.0)
                .child(section_label("InlineStepper"))
                .child(InlineStepper::new(ui_size.into(), 8, 32, "UI font size").suffix(" px")),
        );

    let input_row = row()
        .w(rel(1.0))
        .gap(12.0)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(6.0)
                .child(section_label("FramelessInput (Placeholder)"))
                .child(
                    FramelessInput::single_line(empty_input.into())
                        .label("Search settings")
                        .placeholder("Search settings…"),
                ),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(6.0)
                .child(section_label("FramelessInput (Populated)"))
                .child(
                    FramelessInput::single_line(filled_input.into())
                        .label("Crate filter")
                        .placeholder("Crate name"),
                ),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(6.0)
                .child(section_label("FramelessInput (Redacted)"))
                .child(
                    FramelessInput::redacted(secret_input.into())
                        .label("API key")
                        .placeholder("API key"),
                ),
        );

    let form_section = FormSection::new()
        .title("FormSection + FormRow Alignment Check")
        .row(
            FormRow::new(
                "Appearance",
                SegmentedPill::new(
                    "story-form-appearance",
                    "Appearance",
                    appearance.into(),
                    [
                        (AppearanceMode::System, "System", "system"),
                        (AppearanceMode::Light, "Light", "light"),
                        (AppearanceMode::Dark, "Dark", "dark"),
                    ],
                )
                .build(b),
            )
            .description("Follows macOS Light or Dark appearance automatically."),
        )
        .row(
            FormRow::new(
                "Glass panes",
                ToggleSwitch::new(toggle_off.into(), "Glass panes"),
            )
            .description("Subtle translucency on tiled L1 panes over wallpaper."),
        )
        .row(
            FormRow::new(
                "Copy on select",
                ToggleSwitch::new(toggle_on.into(), "Copy on select"),
            )
            .description("Copy terminal and transcript selections immediately."),
        )
        .row(
            FormRow::new(
                "Content font size",
                InlineStepper::new(content_size.into(), 8, 32, "Content font size").suffix(" px"),
            )
            .description("Applies to transcript prose, tool summaries, and diffs."),
        );

    specimen_shell(
        "03 / Form Controls & Settings Rows",
        scheme,
        PaneFrame::new().padding_steps(5.0).child(
            col()
                .w(rel(1.0))
                .gap(20.0)
                .child(top_matrix)
                .child(input_row)
                .child(form_section),
        ),
    )
}

// ---------------------------------------------------------------------------
// Board 4: Stream Entries, Code/Diff, Menus & Feedback
// ---------------------------------------------------------------------------

fn board_stream_feedback(b: &mut BuildCx<'_>, scheme: ColorScheme) -> El {
    let details_closed = b.signal(false);
    let details_open = b.signal(true);

    let left_pane = PaneFrame::new().padding_steps(4.0).child(
        col()
            .w(rel(1.0))
            .gap(14.0)
            .child(
                col()
                    .w(rel(1.0))
                    .gap(8.0)
                    .child(section_label("LinearEntry (Tool / Error / Working / Subagent / Details)"))
                    .child(
                        LinearEntry::tool("Read(crates/octoii-ui-core/src/theme.rs)")
                            .summary("Read 214 lines"),
                    )
                    .child(
                        LinearEntry::error("Bash(cargo test -p octoii-ui-core)")
                            .summary("1 failed: toggle_off_contrast"),
                    )
                    .child(LinearEntry::working("Verifying Rex surface tokens…"))
                    .child(
                        LinearEntry::subagent("IPC audit · 12s")
                            .trailing(mono_meta("3 tools")),
                    )
                    .child(
                        LinearEntry::details("Thought for 4s (collapsed)", details_closed.into())
                            .expandable(details_closed.into(), |_| {
                                text("Hidden reasoning body").text_xs()
                            }),
                    )
                    .child(
                        LinearEntry::details("Thought for 6s (expanded)", details_open.into())
                            .expandable(details_open.into(), |_| {
                                text("Calibrated solid sRGB L2 surfaces so linear-light alpha compositing never washes out Dark cards.")
                                    .text_xs()
                                    .text_color(ColorToken::TextMuted)
                            }),
                    ),
            )
            .child(
                col()
                    .w(rel(1.0))
                    .gap(8.0)
                    .child(section_label("DiffStat, MonoMeta & Keycaps"))
                    .child(
                        row()
                            .gap(14.0)
                            .align(AlignItems::Center)
                            .child(DiffStat::new(142, 18))
                            .child(DiffStat::new(12, 0))
                            .child(DiffStat::new(0, 4))
                            .child(mono_meta("48.2k · 14:32"))
                            .child(keycap("⌘K"))
                            .child(keycap("⇧⌘P")),
                    ),
            )
            .child(
                col()
                    .w(rel(1.0))
                    .gap(6.0)
                    .child(section_label("Single-Tone Seamless Code Surface"))
                    .child(
                        col()
                            .w(rel(1.0))
                            .rounded_md()
                            .bg(ColorToken::SurfaceElevated)
                            .p(12.0)
                            .gap(6.0)
                            .child(mono_meta("rust"))
                            .child(
                                text("let handle = RuntimeHandle::connect_or_spawn_daemon(&data_dir).await?;")
                                    .text_xs()
                                    .text_family(FontFamilyToken::Mono)
                                    .text_color(ColorToken::Text),
                            ),
                    ),
            ),
    );

    let right_pane = PaneFrame::new().padding_steps(4.0).child(
        col()
            .w(rel(1.0))
            .gap(14.0)
            .child(
                col()
                    .w(rel(1.0))
                    .gap(6.0)
                    .child(section_label("InlineBanner (4 Tones)"))
                    .child(InlineBanner::new(
                        FeedbackTone::Neutral,
                        "Reconnecting to resident daemon…",
                    ))
                    .child(InlineBanner::new(
                        FeedbackTone::Success,
                        "Workspace verified · 0 warnings",
                    ))
                    .child(
                        InlineBanner::new(FeedbackTone::Warning, "Allow `cargo test` in octoii?")
                            .actions(
                                row()
                                    .gap(6.0)
                                    .child(ActionButton::subtle("Deny"))
                                    .child(ActionButton::primary("Allow")),
                            ),
                    )
                    .child(InlineBanner::new(
                        FeedbackTone::Danger,
                        "Sandbox lease expired — retry required",
                    )),
            )
            .child(
                col()
                    .w(rel(1.0))
                    .gap(8.0)
                    .child(section_label("ToastBanner"))
                    .child(
                        row()
                            .gap(10.0)
                            .align(AlignItems::Center)
                            .child(
                                ToastBanner::new(FeedbackTone::Success, "Copied to clipboard")
                                    .action("Undo", |_| {}),
                            )
                            .child(ToastBanner::new(FeedbackTone::Neutral, "Saved")),
                    ),
            )
            .child(
                row()
                    .w(rel(1.0))
                    .gap(16.0)
                    .align(AlignItems::Start)
                    .child(
                        col()
                            .gap(6.0)
                            .child(section_label("ActionMenu (Open)"))
                            .child(ActionMenu::new(vec![
                                vec![
                                    ActionMenuItem::new("menu-copy", "Copy", |_| {}).shortcut("⌘C"),
                                    ActionMenuItem::new("menu-rename", "Rename", |_| {})
                                        .shortcut("⌘R"),
                                ],
                                vec![
                                    ActionMenuItem::new("menu-delete", "Delete", |_| {})
                                        .shortcut("⌫")
                                        .danger(),
                                ],
                            ])),
                    )
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(6.0)
                            .child(section_label("QuietEmptyState"))
                            .child(
                                col()
                                    .w(rel(1.0))
                                    .h(148.0)
                                    .rounded_lg()
                                    .bg(ColorToken::SurfaceElevated)
                                    .align(AlignItems::Center)
                                    .justify(JustifyContent::Center)
                                    .child(
                                        QuietEmptyState::new("No changes")
                                            .icon(icons::GIT_DIFF)
                                            .description("Working tree is clean."),
                                    ),
                            ),
                    ),
            ),
    );

    specimen_shell(
        "04 / Stream Entries, Code, Menus & Feedback",
        scheme,
        row()
            .size(rel(1.0))
            .child(left_pane)
            .child(HoverGapHandle::vertical().gap(PANE_GAP).build(b))
            .child(right_pane),
    )
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency RGBA -> PNG encoder (uncompressed zlib stored blocks)
// ---------------------------------------------------------------------------

fn write_rgba_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    let row_len = (width as usize) * 4;
    assert_eq!(rgba.len(), row_len * (height as usize));

    let mut raw = Vec::with_capacity((row_len + 1) * (height as usize));
    for y in 0..height as usize {
        raw.push(0); // filter type 0 (None)
        raw.extend_from_slice(&rgba[y * row_len..(y + 1) * row_len]);
    }

    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut offset = 0usize;
    while offset < raw.len() {
        let len = (raw.len() - offset).min(65535);
        let is_final = u8::from(offset + len == raw.len());
        zlib.push(is_final);
        let len16 = len as u16;
        zlib.extend_from_slice(&len16.to_le_bytes());
        zlib.extend_from_slice(&(!len16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type: RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);

    fs::write(path, png).expect("write PNG file");
}

fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32(chunk_type, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &byte in data {
        s1 = (s1 + u32::from(byte)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}
