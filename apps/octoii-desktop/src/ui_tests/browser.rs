use octara::model::native::{NativeSlot, TypedNativeEvent};
use octara_webview::{NavigationState, WebViewCommand, WebViewEvent};

use super::*;

impl Ui {
    fn expect_browser_command(&mut self, button: &str, expected: WebViewCommand) {
        let tree = self.runtime_window().tree();
        let target = tree.guard(tree.test_ids(button)[0]);
        let app = self.driver.app_mut();
        // Read the typed request before the headless WebView mock consumes it.
        app.dispatch(
            self.window,
            Input::Host(HostReply::AccessibilityAction {
                target,
                action: A11yAction::Press,
            }),
        )
        .unwrap();
        self.assert_browser_command(expected);
    }

    fn assert_browser_command(&mut self, expected: WebViewCommand) {
        let commands = self
            .driver
            .app_mut()
            .runtime_mut()
            .take_typed_native_commands();
        assert!(
            commands.iter().any(|(window, command)| {
                *window == self.window
                    && command.payload.downcast_ref::<WebViewCommand>() == Some(&expected)
            }),
            "expected Browser command {expected:?}: {commands:?}"
        );
    }
}

#[tokio::test]
async fn browser_underlay_keeps_commands_and_palette_interactive() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Native browsing", None).await;
        let mut ui = Ui::launch_on(
            runtime.clone(),
            SCREEN_WIDE,
            Arc::new(FixturePlatform {
                native_browser: true,
                ..FixturePlatform::default()
            }),
        );
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Native browsing").await;
        ui.press("thread-panel-toggle");
        ui.press("panel-new-tab");
        ui.press("panel-open-browser");
        ui.tap("panel-browser-url");
        ui.text("example.invalid/start");
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_node("panel-browser-native").await;

        {
            let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
            let id = tree.test_ids("panel-browser-native")[0];
            let native = tree.native(id).unwrap();
            assert_eq!(native.slot, NativeSlot::Underlay);
            assert!(native.live);
        }
        ui.key(Key::Char('l'), Modifiers::META);
        ui.text("example.invalid/current");
        ui.key(Key::Enter, Modifiers::empty());
        assert_eq!(
            ui.node("panel-browser-url").value.as_deref(),
            Some("https://example.invalid/current")
        );
        assert!(!ui.node("panel-browser-forward").interactive);

        ui.key(Key::Char('['), Modifiers::META);
        assert_eq!(
            ui.node("panel-browser-url").value.as_deref(),
            Some("https://example.invalid/start")
        );
        ui.key(Key::Char(']'), Modifiers::META);
        assert_eq!(
            ui.node("panel-browser-url").value.as_deref(),
            Some("https://example.invalid/current")
        );
        let native = ui.runtime_window().tree().test_ids("panel-browser-native")[0];
        ui.driver
            .app()
            .runtime()
            .module_dispatcher()
            .emit_native_event(
                ui.window,
                native.into(),
                TypedNativeEvent::new(
                    "navigation",
                    WebViewEvent::Navigation(NavigationState {
                        url: Some("https://example.invalid/current".into()),
                        title: Some("Current page".into()),
                        can_go_back: true,
                        ..NavigationState::default()
                    }),
                    None,
                ),
            )
            .unwrap();
        ui.driver.app_mut().runtime_mut().settle().unwrap();
        ui.expect_browser_command("panel-browser-reload", WebViewCommand::Reload);
        ui.driver
            .app()
            .runtime()
            .module_dispatcher()
            .emit_native_event(
                ui.window,
                native.into(),
                TypedNativeEvent::new(
                    "navigation",
                    WebViewEvent::Navigation(NavigationState {
                        url: Some("https://example.invalid/current".into()),
                        loading: true,
                        ..NavigationState::default()
                    }),
                    None,
                ),
            )
            .unwrap();
        ui.driver.app_mut().runtime_mut().settle().unwrap();
        assert!(ui.has("panel-browser-stop"));
        ui.driver
            .app_mut()
            .dispatch(
                ui.window,
                Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                    Key::Char('r'),
                    Modifiers::META,
                ))),
            )
            .unwrap();
        ui.assert_browser_command(WebViewCommand::StopLoading);
        ui.key(Key::Char('l'), Modifiers::META);
        ui.text("uncommitted edit");
        ui.key(Key::Escape, Modifiers::empty());
        assert_eq!(
            ui.node("panel-browser-url").value.as_deref(),
            Some("https://example.invalid/current")
        );
        assert_eq!(
            ui.node("panel-browser-navigation").geometry.unwrap().rect.h,
            32.0
        );
        ui.capture_workbench_fixture("rex-browser.png");
        ui.key(Key::Char('k'), Modifiers::META);
        assert!(ui.has("panel-browser-native"));
        ui.wait_for_node("command-palette-search").await;
        ui.text("New thread");
        assert!(has_text(&ui.snapshot(), "New thread"));
        ui.key(Key::Escape, Modifiers::empty());
        assert!(!ui.has("command-palette"));
        let split_width = ui.width("panel-browser-native");
        ui.press("panel-fill");
        assert_eq!(ui.node("panel-browser-native").target.node(), Some(native));
        assert!(ui.width("panel-browser-native") > split_width);
        ui.press("panel-fill");
        assert_eq!(ui.width("panel-browser-native"), split_width);

        ui.command("octoii.panel");
        assert!(!ui.runtime_window().tree().is_live(native));
        ui.press("thread-panel-toggle");
        assert_ne!(ui.node("panel-browser-native").target.node(), Some(native));
        ui.press("panel-close-browser");
        assert!(!ui.has("right-panel"));
        assert!(!ui.has("panel-browser-native"));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}
