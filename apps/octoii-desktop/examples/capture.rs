//! Capture 2x Retina Metal reference screenshots of Octoii on macOS.
//!
//! Usage:
//! `cargo run -p octoii-desktop --offline --example capture -- /path/to/output`

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    {
        macos::run()
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err("Octoii Metal captures require macOS".into())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        error::Error,
        fs,
        path::PathBuf,
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };

    use octara::{
        CaptureSource, HostReply, Input, Picture,
        model::interaction::input::{
            Button as PointerButton, InteractionEvent, Modifiers, PointerId, PointerKind,
        },
        prelude::*,
    };
    use octara_inspect::{HeadlessDriver, driver::PaintedCapture};
    use octara_render_metal::{MetalFrameSession, RenderDevice};
    use octoii_host::{
        HostRuntime,
        app::{AppHost, FixtureBackend, fixture_backend::DemoIds},
    };
    use octoii_ui::{AppShell, overview::OVERVIEW_LIST_ID, theme::ThemeMode};

    const SCALE: f32 = 2.0;

    #[derive(Clone, Copy)]
    enum Scene {
        Desktop,
        DesktopRunFold,
        DesktopApproval,
        DesktopSplits,
        DesktopPalette,
        DesktopSettings,
        CompactHome,
        CompactSession,
    }

    struct Case {
        name: &'static str,
        scheme: ColorScheme,
        size: Size,
        scene: Scene,
    }

    pub fn run() -> Result<(), Box<dyn Error>> {
        let mut args = std::env::args_os().skip(1);
        let first = args
            .next()
            .ok_or("usage: capture OUTPUT_DIR | --live light|dark")?;
        if first == "--live" {
            let (mode, size) = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
                Some("light") => (ThemeMode::Light, Size::new(1360.0, 880.0)),
                Some("dark") => (ThemeMode::Dark, Size::new(1360.0, 880.0)),
                Some("compact-light") => (ThemeMode::Light, Size::new(390.0, 844.0)),
                Some("compact-dark") => (ThemeMode::Dark, Size::new(390.0, 844.0)),
                _ => {
                    return Err(
                        "usage: capture --live light|dark|compact-light|compact-dark".into(),
                    );
                }
            };
            let fixture = Arc::new(FixtureBackend::demo());
            let host = Arc::new(AppHost::new(Arc::new(HostRuntime::new()?), fixture));
            let app = AppShell::new(host)
                .with_theme(mode)
                .with_viewport(size)
                .definition();
            octara_host_native::run_app(app)?;
            return Ok(());
        }
        let dir = PathBuf::from(first);
        fs::create_dir_all(&dir)?;

        let cases = [
            Case {
                name: "h4_2_desktop_working_light",
                scheme: ColorScheme::Light,
                size: Size::new(1360.0, 880.0),
                scene: Scene::Desktop,
            },
            Case {
                name: "h4_2_desktop_working_dark",
                scheme: ColorScheme::Dark,
                size: Size::new(1360.0, 880.0),
                scene: Scene::Desktop,
            },
            Case {
                name: "h4_2_desktop_runfold_dark",
                scheme: ColorScheme::Dark,
                size: Size::new(1360.0, 880.0),
                scene: Scene::DesktopRunFold,
            },
            Case {
                name: "h4_2_desktop_approval_dark",
                scheme: ColorScheme::Dark,
                size: Size::new(1360.0, 880.0),
                scene: Scene::DesktopApproval,
            },
            Case {
                name: "h4_2_desktop_splits_dark",
                scheme: ColorScheme::Dark,
                size: Size::new(1360.0, 880.0),
                scene: Scene::DesktopSplits,
            },
            Case {
                name: "h4_2_desktop_palette_dark",
                scheme: ColorScheme::Dark,
                size: Size::new(1360.0, 880.0),
                scene: Scene::DesktopPalette,
            },
            Case {
                name: "h4_2_desktop_settings_dark",
                scheme: ColorScheme::Dark,
                size: Size::new(1360.0, 880.0),
                scene: Scene::DesktopSettings,
            },
            Case {
                name: "h4_2_compact_home_dark",
                scheme: ColorScheme::Dark,
                size: Size::new(390.0, 844.0),
                scene: Scene::CompactHome,
            },
            Case {
                name: "h4_2_compact_thread_light",
                scheme: ColorScheme::Light,
                size: Size::new(390.0, 844.0),
                scene: Scene::CompactSession,
            },
            Case {
                name: "h4_2_compact_thread_dark",
                scheme: ColorScheme::Dark,
                size: Size::new(390.0, 844.0),
                scene: Scene::CompactSession,
            },
        ];

        let mut session = MetalFrameSession::new(RenderDevice::system_default_frame()?)?;
        let mut capture = PaintedCapture::new(move |frame, assets| {
            session.capture(frame, assets).map_err(|e| e.to_string())
        });

        for case in cases {
            let picture = paint(&mut capture, &case)?;
            let path = dir.join(format!("{}.png", case.name));
            write_png(&path, &picture)?;
            println!(
                "{} ({}x{})",
                path.display(),
                picture.width(),
                picture.height()
            );
        }
        Ok(())
    }

    fn write_png(path: &PathBuf, picture: &Picture) -> Result<(), Box<dyn Error>> {
        let mut encoder =
            png::Encoder::new(fs::File::create(path)?, picture.width(), picture.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(picture.rgba())?;
        writer.finish()?;
        Ok(())
    }

    fn settle(driver: &mut HeadlessDriver) -> Result<(), Box<dyn Error>> {
        let now = driver.app().runtime().now();
        driver.advance_to(now + Duration::from_millis(16))?;
        Ok(())
    }

    fn wait_for(
        driver: &mut HeadlessDriver,
        predicate: impl Fn(&HeadlessDriver) -> bool,
    ) -> Result<(), Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !predicate(driver) {
            if Instant::now() >= deadline {
                return Err("timed out waiting for UI state".into());
            }
            settle(driver)?;
            thread::yield_now();
        }
        Ok(())
    }

    fn activate(
        driver: &mut HeadlessDriver,
        surface: SurfaceId,
        id: &str,
    ) -> Result<(), Box<dyn Error>> {
        let tree = driver
            .app()
            .runtime()
            .surface(surface)
            .ok_or("missing surface")?
            .tree();
        let target = tree.guard(
            *tree
                .test_ids(id)
                .first()
                .ok_or(format!("missing test_id {id}"))?,
        );
        driver.dispatch(
            surface,
            Input::Host(HostReply::SemanticAction {
                target,
                action: SemanticAction::Activate,
            }),
        )?;
        Ok(())
    }

    fn click_node(
        driver: &mut HeadlessDriver,
        surface: SurfaceId,
        id: &str,
    ) -> Result<(), Box<dyn Error>> {
        settle(driver)?;
        let (center, target) = {
            let surf = driver
                .app()
                .runtime()
                .surface(surface)
                .ok_or("missing surface")?;
            let node = *surf
                .tree()
                .test_ids(id)
                .first()
                .ok_or(format!("missing test_id {id}"))?;
            let rect = surf
                .devtools_node_bounds(node)
                .ok_or(format!("missing layout bounds for {id}"))?;
            let center = Point::new(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
            let target = surf
                .hit_test(center)
                .ok_or(format!("hit_test missed {id}"))?;
            (center, target)
        };
        driver.dispatch(
            surface,
            Input::Interaction(InteractionEvent::PointerDown {
                id: PointerId(1),
                kind: PointerKind::Mouse,
                target,
                pos: center,
                button: PointerButton::Primary,
                mods: Modifiers::default(),
            }),
        )?;
        driver.dispatch(
            surface,
            Input::Interaction(InteractionEvent::PointerUp {
                id: PointerId(1),
                target: Some(target),
                pos: center,
                mods: Modifiers::default(),
            }),
        )?;
        settle(driver)?;
        Ok(())
    }

    fn paint(capture: &mut PaintedCapture, case: &Case) -> Result<Picture, Box<dyn Error>> {
        let fixture = Arc::new(FixtureBackend::demo());
        let host = Arc::new(AppHost::new(Arc::new(HostRuntime::new()?), fixture));
        let theme_mode = match case.scheme {
            ColorScheme::Light => ThemeMode::Light,
            ColorScheme::Dark => ThemeMode::Dark,
        };
        let mut driver = HeadlessDriver::default();
        driver
            .app_mut()
            .runtime_mut()
            .set_system_preferences(SystemPreferences {
                color_scheme: case.scheme,
                ..Default::default()
            })?;
        let app = AppShell::new(host)
            .with_theme(theme_mode)
            .with_viewport(case.size)
            .definition();
        let windows = app.launch_with_window_options(driver.app_mut(), None, |options| {
            options.viewport.size = case.size;
            options.viewport.scale = SCALE;
        })?;
        let window = *windows.first().ok_or("expected one surface")?;

        let working_row = format!("{OVERVIEW_LIST_ID}-row-{}", DemoIds::WORKING);
        let approval_row = format!("{OVERVIEW_LIST_ID}-row-{}", DemoIds::APPROVAL);
        let delivery_row = format!("{OVERVIEW_LIST_ID}-row-{}", DemoIds::DELIVERY);

        wait_for(&mut driver, |d| {
            let tree = d.app().runtime().surface(window).unwrap().tree();
            !tree.test_ids(&working_row).is_empty()
        })?;

        match case.scene {
            Scene::Desktop => {
                wait_for(&mut driver, |d| {
                    let tree = d.app().runtime().surface(window).unwrap().tree();
                    !tree.test_ids("thread-working-strip").is_empty()
                        && !tree.test_ids("timeline-turn-0").is_empty()
                })?;
            }
            Scene::DesktopRunFold => {
                activate(&mut driver, window, &delivery_row)?;
                wait_for(&mut driver, |d| {
                    !d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("run-fold-toggle-0")
                        .is_empty()
                })?;
                activate(&mut driver, window, "run-fold-toggle-0")?;
                wait_for(&mut driver, |d| {
                    !d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("inline-diff-app.rs")
                        .is_empty()
                })?;
            }
            Scene::DesktopApproval => {
                activate(&mut driver, window, &approval_row)?;
                wait_for(&mut driver, |d| {
                    !d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("approval-details-toggle")
                        .is_empty()
                })?;
                click_node(&mut driver, window, "approval-details-toggle")?;
                wait_for(&mut driver, |d| {
                    !d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("approval-details")
                        .is_empty()
                })?;
            }
            Scene::DesktopSplits => {
                wait_for(&mut driver, |d| {
                    let tree = d.app().runtime().surface(window).unwrap().tree();
                    !tree.test_ids("session-title").is_empty()
                })?;
                activate(&mut driver, window, "pane-split-h/pane-1")?;
                wait_for(&mut driver, |d| {
                    d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("session-title")
                        .len()
                        == 2
                })?;
                activate(&mut driver, window, &approval_row)?;
                activate(&mut driver, window, "pane-split-v/pane-4")?;
                wait_for(&mut driver, |d| {
                    d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("session-title")
                        .len()
                        == 3
                })?;
                activate(&mut driver, window, &delivery_row)?;
            }
            Scene::DesktopPalette => {
                wait_for(&mut driver, |d| {
                    let tree = d.app().runtime().surface(window).unwrap().tree();
                    !tree.test_ids("session-title").is_empty()
                })?;
                activate(&mut driver, window, "pane-split-h/pane-1")?;
                wait_for(&mut driver, |d| {
                    d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("session-title")
                        .len()
                        == 2
                })?;
                activate(&mut driver, window, "workspace-quick-switch")?;
                wait_for(&mut driver, |d| {
                    !d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("quick-switcher-overlay")
                        .is_empty()
                })?;
            }
            Scene::DesktopSettings => {
                wait_for(&mut driver, |d| {
                    let tree = d.app().runtime().surface(window).unwrap().tree();
                    !tree.test_ids("session-title").is_empty()
                })?;
                activate(&mut driver, window, "desktop-settings-button")?;
                wait_for(&mut driver, |d| {
                    !d.app()
                        .runtime()
                        .surface(window)
                        .unwrap()
                        .tree()
                        .test_ids("settings-overlay")
                        .is_empty()
                })?;
            }
            Scene::CompactHome => {}
            Scene::CompactSession => {
                activate(&mut driver, window, &working_row)?;
                wait_for(&mut driver, |d| {
                    let tree = d.app().runtime().surface(window).unwrap().tree();
                    !tree.test_ids("compact-session-detail").is_empty()
                        && !tree.test_ids("timeline-turn-0").is_empty()
                })?;
            }
        }

        for _ in 0..8 {
            settle(&mut driver)?;
        }

        let captured = capture.capture_window(driver.app_mut(), window, CaptureSource::Painted)?;
        Ok(captured.picture)
    }
}
