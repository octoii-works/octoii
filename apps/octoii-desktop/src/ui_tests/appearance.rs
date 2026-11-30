use octara::{
    ClipboardItem, HostCommand,
    prelude::{ColorToken, Density, VibrancyMaterial, WindowMaterial},
};

use super::*;

#[tokio::test]
async fn system_preferences_retheme_the_window_and_its_modal_in_place() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press("sidebar-settings");
        let root = ui.node("octoii").target.node().unwrap();
        let modal = ui.node("settings").target.node().unwrap();
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.theme_at(root).scheme, ColorScheme::Light);
        assert_eq!(tree.theme_at(modal).scheme, ColorScheme::Light);
        let light = tree.visual(modal).background;

        ui.set_system_scheme(ColorScheme::Dark);
        assert_eq!(ui.node("octoii").target.node(), Some(root));
        assert_eq!(ui.node("settings").target.node(), Some(modal));
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.theme_at(root).scheme, ColorScheme::Dark);
        assert_eq!(tree.theme_at(modal).scheme, ColorScheme::Dark);
        assert_ne!(tree.visual(modal).background, light);

        ui.press("settings-close");
        ui.press("composer-model");
        let popup = ui.node("composer-model-popover");
        assert!(popup.geometry.unwrap().rect.h <= 310.0);
        let picker = popup.target.node().unwrap();
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        let theme = tree.theme_at(picker);
        assert_eq!(theme.scheme, ColorScheme::Dark);
        let dark = tree.visual(picker);
        assert_eq!(
            dark.background,
            Some(theme.get(ColorToken::SurfaceElevated))
        );
        assert!(
            dark.material
                .unwrap()
                .resolve(theme, false, false)
                .backdrop
                .is_none()
        );
        ui.set_system_scheme(ColorScheme::Light);
        assert_eq!(
            ui.node("composer-model-popover").target.node(),
            Some(picker)
        );
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        let theme = tree.theme_at(picker);
        assert_eq!(theme.scheme, ColorScheme::Light);
        let light = tree.visual(picker);
        assert_eq!(
            light.background,
            Some(theme.get(ColorToken::SurfaceElevated))
        );
        assert_ne!(light.background, dark.background);

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn window_translucency_opt_in_applies_in_place_and_persists() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let platform = Arc::new(FixturePlatform::default());
        let mut ui = Ui::launch_on(runtime.clone(), SCREEN_WIDE, platform.clone());
        assert_eq!(
            ui.driver
                .app()
                .runtime()
                .window(ui.window)
                .unwrap()
                .presentation()
                .material,
            WindowMaterial::Opaque
        );
        ui.press("sidebar-settings");
        ui.press("appearance-advanced");
        ui.press("settings-opaque-windows");
        assert_eq!(
            ui.driver
                .app()
                .runtime()
                .window(ui.window)
                .unwrap()
                .presentation()
                .material,
            WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
        );
        assert!(ui.driver.take_host_commands().iter().any(|command| matches!(command,
            HostCommand::UpdateWindowPresentation { window, material: WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar), .. }
                if *window == ui.window
        )));
        ui.wait_for("the translucent window preference is saved", |_| {
            platform
                .saved_theme
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|theme| !theme.light.palette.opaque_windows)
        })
        .await;
        ui.close();

        let ui = Ui::launch_on(runtime.clone(), SCREEN_WIDE, platform);
        assert_eq!(
            ui.driver
                .app()
                .runtime()
                .window(ui.window)
                .unwrap()
                .presentation()
                .material,
            WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
        );
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn appearance_preferences_apply_to_the_open_thread() {
    use octoii_ui::theme::{DiffMarkers, ReduceMotion, ThemePreset, ThemeSettings, ThemeVariant};

    let reply = "Review the `change`.\n\n```rust\nlet change = true;\n```";
    let write = tool_call(
        "execute",
        "change-notes",
        json!({"code": "return await tools.fs.write({path:'notes.txt', content:'updated notes\\n'});"}),
    );
    let (models, model) = fixture_models(mock([response(write), assistant_reply(reply)]));
    with_daemon(models, move |profile| async move {
        let workspace = git_workspace(profile.parent().unwrap());
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Customize appearance", Some(workspace)).await;
        let platform = Arc::new(FixturePlatform::default());
        let mut ui = Ui::launch_on(runtime.clone(), SCREEN_WIDE, platform.clone());
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Customize appearance").await;
        ui.press("thread-details");
        ui.send("Review the changes").await;
        ui.wait_for_code("let change = true;").await;
        let dock_width = ui.width("thread-dock");
        assert_eq!(ui.font_size("Review the change."), 14.0);
        assert_eq!(ui.font_size("let change = true;"), 12.0);

        ui.press("sidebar-settings");
        assert!(has_text(&ui.snapshot(), "Default"));
        assert!(!ui.has("appearance-content-font-size"));
        ui.press("appearance-advanced");
        ui.press("appearance-density-comfortable");
        ui.replace_text("appearance-ui-font-size", "16");
        ui.replace_text("appearance-content-font-size", "19");
        ui.replace_text("appearance-code-font-size", "14");
        ui.press("appearance-reduce-motion-on");
        ui.press("appearance-separate-modes");
        ui.press("appearance-full-width");
        ui.press("appearance-diff-markers-plus-minus");
        ui.wait_for("appearance preferences are saved", |_| {
            platform
                .saved_theme
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|theme| {
                    theme.ui_font_size == 16
                        && theme.content_font_size == 19
                        && theme.code_font_size == 14
                        && theme.density == Density::Comfortable
                        && theme.reduce_motion == ReduceMotion::On
                        && theme.separate_modes
                        && theme.full_width_pages
                        && theme.diff_markers == DiffMarkers::PlusMinus
                })
        })
        .await;
        ui.press("settings-close");
        assert!(ui.width("thread-dock") > dock_width);
        assert_eq!(ui.font_size("Review the change."), 19.0);
        assert_eq!(ui.font_size("let change = true;"), 14.0);
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        let root = tree.test_ids("octoii")[0];
        assert_eq!(tree.text_style(root).font_size, 16.0);
        assert_eq!(tree.theme_at(root).density(), Density::Comfortable);
        assert_eq!(
            tree.visual(tree.test_ids("composer-send")[0]).motion.color,
            octara::prelude::Curve::Instant
        );

        ui.press("thread-changes");
        let line = "panel-diff-line-unified-2";
        ui.wait_for_node(line).await;
        let row = ui.node(line).target.node().unwrap();
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        let marker = tree
            .subtree(row)
            .find(|&id| tree.text(id).is_some_and(|text| text.text.as_ref() == "+"))
            .expect("the added line has a plus marker");
        assert_eq!(tree.text_style(marker).font_size, 14.0);
        assert!(
            tree.visual(row)
                .background
                .is_none_or(|color| color.components[3] == 0.0)
        );

        ui.press("sidebar-settings");
        ui.press("appearance-reset");
        ui.wait_for("appearance defaults are restored", |_| {
            platform.saved_theme.lock().unwrap().as_ref() == Some(&ThemeSettings::default())
        })
        .await;
        assert!(has_text(&ui.snapshot(), "Default"));
        ui.press("theme-copy");
        let exported =
            octoii_ui::theme::export_codex_theme(&ThemePreset::Default.spec(ThemeVariant::Light));
        assert!(
            ui.driver
                .take_host_commands()
                .iter()
                .any(|command| matches!(command,
                    HostCommand::Service {
                        request: octara::prelude::ServiceRequest::WriteClipboard { items }, ..
                    } if matches!(items.as_slice(), [ClipboardItem::Text(text)] if text == &exported)
                ))
        );

        ui.press("theme-import-open");
        ui.wait_for_node("theme-import-text").await;
        let imported = ThemePreset::Nord.spec(ThemeVariant::Dark);
        ui.replace_text(
            "theme-import-text",
            &octoii_ui::theme::export_codex_theme(&imported),
        );
        ui.press("theme-import");
        ui.wait_for("the imported Dark theme is active", |tree| {
            has_text(tree, "Theme imported")
                && platform
                    .saved_theme
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|theme| {
                        theme.active(ThemeVariant::Light) == &imported
                            && theme.light == ThemePreset::Default.spec(ThemeVariant::Light)
                    })
        })
        .await;
        ui.close();

        let mut compact = Ui::launch_on(runtime.clone(), SCREEN_COMPACT, platform);
        compact.press("show-sidebar");
        compact.press("sidebar-settings");
        assert!(compact.width("settings") <= SCREEN_COMPACT.width);
        assert!(compact.has("theme-preset"));
        compact.press("appearance-advanced");
        assert!(compact.has("appearance-diff-markers-color"));
        compact.press("settings-close");
        assert!(!compact.has("settings"));
        compact.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}
