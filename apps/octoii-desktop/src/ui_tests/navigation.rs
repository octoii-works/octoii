use octara::prelude::WindowViewport;

use super::*;

#[tokio::test]
async fn sidebar_visibility_follows_the_viewport_at_launch_and_on_resize() {
    let (models, _) = fixture_models(mock([]));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let mut compact = Ui::launch(runtime.clone(), SCREEN_COMPACT);
        assert!(!compact.has("sidebar"));
        assert!(!compact.has("sidebar-drawer"));
        compact.close();

        let resize = |ui: &mut Ui, size: Size| {
            let viewport = ui.snapshot().viewport;
            ui.dispatch(Input::Host(HostReply::ViewportChanged(WindowViewport {
                size,
                ..viewport
            })));
        };
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        assert!(ui.has("sidebar"));
        resize(&mut ui, SCREEN_COMPACT);
        assert!(!ui.has("sidebar"));
        assert!(!ui.has("sidebar-drawer"));
        ui.press("show-sidebar");
        assert!(ui.has("sidebar-drawer"));
        resize(&mut ui, SCREEN_WIDE);
        assert!(ui.has("sidebar"));
        assert!(!ui.has("sidebar-drawer"));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn sidebar_keyboard_previews_one_projected_sequence_and_resets_empty_filters() {
    let (models, model) = fixture_models(mock([]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let first = create_thread(&runtime, &model, "First completed thread", None).await;
        let second = create_thread(&runtime, &model, "Second completed thread", None).await;
        let third = create_thread(&runtime, &model, "Third completed thread", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        let third_id = sidebar_id(&third);
        let first_id = sidebar_id(&first);
        let second_id = sidebar_id(&second);
        let target = ui.node(&third_id).target;
        let first_width = ui.width(&format!("sidebar-thread-title-{first}"));
        ui.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        ui.key(Key::Char('2'), Modifiers::empty());
        ui.wait_for_title("First completed thread").await;
        let focused = ui.node(&first_id).target;
        assert_eq!(ui.snapshot().focus, Some(focused));
        assert_eq!(
            ui.width(&format!("sidebar-thread-title-{first}")),
            first_width
        );

        let mut repeated_up = KeyEvent::new(Key::Up, Modifiers::empty());
        repeated_up.repeat = true;
        ui.act(focused, AgentAction::Key { event: repeated_up });
        let focused = ui.node(&second_id).target;
        assert_eq!(ui.snapshot().focus, Some(focused));
        assert_eq!(
            text_of(&ui.snapshot(), "thread-title"),
            Some("First completed thread")
        );
        ui.advance_frame();
        ui.wait_for_title("Second completed thread").await;

        ui.replace_text("sidebar-search", "no matching thread");
        assert!(ui.has("sidebar-empty"));
        ui.press("sidebar-filter-clear");
        assert!(!ui.has("sidebar-empty"));
        assert!(ui.has(&first_id));
        assert!(ui.has(&second_id));
        assert!(ui.has(&third_id));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn app_rail_uses_icon_buttons_and_marks_armed_automations() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Release schedule", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);

        let tree = ui.snapshot();
        let rail = node(&tree, "app-rail").unwrap();
        assert_eq!(rail.geometry.unwrap().rect.w, 40.0);
        let descendants = tree.nodes.iter().filter(|item| {
            let mut parent = item.parent;
            while let Some(target) = parent {
                if target == rail.target {
                    return item.shown;
                }
                parent = tree
                    .nodes
                    .iter()
                    .find(|node| node.target == target)
                    .and_then(|node| node.parent);
            }
            false
        });
        let mut buttons = Vec::new();
        for item in descendants {
            assert!(
                item.text.is_none(),
                "rail labels should be accessible names: {item:?}"
            );
            if item.role == Some(Role::Button) {
                let rect = item.geometry.unwrap().rect;
                assert_eq!((rect.w, rect.h), (28.0, 28.0));
                buttons.push(item.label.as_deref());
            }
        }
        assert_eq!(
            buttons,
            [
                Some("Threads"),
                Some("Automations"),
                Some("Daemon and peers"),
                Some("Account"),
                Some("Settings"),
            ],
        );
        assert!(!ui.has("sidebar-automation-active"));

        runtime
            .schedule_watch(
                &thread,
                Duration::from_secs(3600),
                "Check the release".into(),
            )
            .await
            .unwrap();
        ui.wait_for_node("sidebar-automation-active").await;

        ui.press("sidebar-settings");
        ui.wait_for_node("settings").await;
        ui.press("settings-close");
        ui.press("sidebar-automations");
        ui.wait_for_node("automations").await;
        ui.press("sidebar-peers");
        ui.wait_for_node("sidebar-daemon-status").await;
        ui.press("sidebar-pair");
        ui.wait_for_node("device-enrollment-request").await;

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn sidebar_undo_restores_archive_and_delete_and_restarts_the_delete_grace_period() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Release rehearsal", None).await;
        let reader = ReadProfile::open(&profile).await.unwrap();
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        let thread_row = sidebar_id(&thread);

        open_thread_menu(&mut ui, &thread);
        ui.press(&format!("sidebar-settle-{thread}"));
        ui.wait_for_node("sidebar-undo-action").await;
        assert!(reader.thread(&thread).await.unwrap().archived);
        assert!(!ui.has(&thread_row));

        ui.press("sidebar-undo-action");
        ui.wait_for(
            "Undo returns the archived thread to the active list",
            |tree| {
                node(tree, &thread_row).is_some() && node(tree, "sidebar-settled-toggle").is_none()
            },
        )
        .await;
        assert!(!reader.thread(&thread).await.unwrap().archived);

        ui.press(&thread_row);
        ui.wait_for_title("Release rehearsal").await;
        open_thread_menu(&mut ui, &thread);
        ui.press(&format!("sidebar-delete-{thread}"));
        let first_delete = ui.driver.app().runtime().now();
        assert!(ui.has("new-thread-page"));
        assert!(!ui.has(&thread_row));

        ui.driver
            .advance_to(first_delete + Duration::from_secs(3))
            .unwrap();
        ui.press("sidebar-undo-action");
        assert!(ui.has(&thread_row));
        assert_eq!(
            text_of(&ui.snapshot(), "thread-title"),
            Some("Release rehearsal")
        );
        assert!(reader.thread(&thread).await.is_ok());

        open_thread_menu(&mut ui, &thread);
        ui.press(&format!("sidebar-delete-{thread}"));
        let second_delete = ui.driver.app().runtime().now();
        ui.driver
            .advance_to(first_delete + Duration::from_secs(6))
            .unwrap();
        assert!(ui.has("sidebar-undo-action"));
        assert!(reader.thread(&thread).await.is_ok());

        ui.driver
            .advance_to(second_delete + Duration::from_secs(6))
            .unwrap();
        ui.wait_for("the second deletion reaches the durable catalog", |_| {
            !runtime
                .reactive()
                .snapshot()
                .catalog
                .threads
                .contains_key(&thread)
        })
        .await;
        assert!(!ui.has("sidebar-undo-action"));
        assert!(matches!(
            reader.thread(&thread).await,
            Err(octoii_client::Error::UnknownThread(_))
        ));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

fn open_thread_menu(ui: &mut Ui, thread: &str) {
    let row = ui.node(&sidebar_id(thread));
    ui.act(
        row.target,
        AgentAction::Accessibility {
            action: A11yAction::ShowContextMenu,
        },
    );
}

#[tokio::test]
async fn command_palette_groups_search_results_and_restores_recent_workspace_actions() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let workspace_path = git_workspace(profile.parent().unwrap());
        let workspace = runtime
            .register_workspace(workspace_path.clone())
            .await
            .unwrap();
        let thread = create_thread(&runtime, &model, "Palette fixture", Some(workspace_path)).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Palette fixture").await;

        ui.key(Key::Char('k'), Modifiers::META);
        ui.text("workspace diff");
        let tree = ui.snapshot();
        assert!(palette_heading(&tree, "Views"));
        assert!(node(&tree, "command-palette-option-panel/changes").is_some());
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_node("panel-changes").await;
        assert!(!ui.has("command-palette"));

        ui.key(Key::Char('k'), Modifiers::META);
        let tree = ui.snapshot();
        assert!(palette_heading(&tree, "Recent"));
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| {
                    node.shown
                        && node.test_id.as_deref() == Some("command-palette-option-panel/changes")
                })
                .count(),
            1,
        );
        ui.text("new thread in workspace");
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_node("command-palette-back").await;
        assert!(palette_heading(&ui.snapshot(), "Workspace"));
        ui.text(&workspace.name);
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for("the workspace is preselected in the new draft", |tree| {
            node(tree, "new-thread-workspace").is_some() && has_text(tree, &workspace.name)
        })
        .await;
        assert!(!ui.has("command-palette"));

        let restart = ui.driver.app().export_persisted();
        ui.close();
        let mut driver = HeadlessDriver::default();
        assert!(driver.app_mut().import_persisted(restart));
        let [window] = driver
            .launch(octoii_ui::app(
                runtime.clone(),
                Arc::new(FixturePlatform::default()),
            ))
            .unwrap()
            .try_into()
            .unwrap();
        let mut ui = Ui::new(driver, window);
        ui.key(Key::Char('k'), Modifiers::META);
        let tree = ui.snapshot();
        assert!(palette_heading(&tree, "Recent"));
        let workspace_action = format!("command-palette-option-workspace/{}", workspace.id);
        assert!(node(&tree, &workspace_action).is_some());
        ui.key(Key::Enter, Modifiers::empty());
        assert!(!ui.has("command-palette"));
        ui.wait_for("the recent action selects its workspace", |tree| {
            node(tree, "new-thread-workspace").is_some() && has_text(tree, &workspace.name)
        })
        .await;

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

fn palette_heading(tree: &TreeSnapshot, title: &str) -> bool {
    tree.nodes.iter().any(|node| {
        node.shown && node.role == Some(Role::Heading) && node.text.as_deref() == Some(title)
    })
}
