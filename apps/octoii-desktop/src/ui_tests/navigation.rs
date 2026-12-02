use octara::prelude::WindowViewport;

use super::*;

#[tokio::test]
async fn workspace_history_restores_native_pages_and_compact_panels() {
    let (models, model) = fixture_models(mock([]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "A thread to inspect", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("A thread to inspect").await;

        let open = |ui: &mut Ui, url| {
            use octara::prelude::{SystemEvent, UrlPayload, UrlSource};
            ui.driver
                .app_mut()
                .dispatch_system(
                    Some(ui.window),
                    SystemEvent::OpenUrl(
                        UrlPayload::new(url, UrlSource::ApplicationLaunch).unwrap(),
                    ),
                )
                .unwrap()
                .handled
        };
        assert!(!open(&mut ui, "octoii://app.invalid/automations"));
        assert!(open(&mut ui, "octoii://app/automations"));
        assert!(ui.has("automations"));
        ui.press("navigation-back");
        assert!(ui.has("conversation"));
        assert_eq!(ui.snapshot().focus, Some(ui.node("thread-title").target));
        ui.press("navigation-forward");
        assert!(ui.has("automations"));
        ui.press("navigation-back");

        let resize = |ui: &mut Ui, size| {
            let viewport = ui.snapshot().viewport;
            ui.dispatch(Input::Host(HostReply::ViewportChanged(WindowViewport {
                size,
                ..viewport
            })));
        };
        resize(&mut ui, SCREEN_COMPACT);

        ui.press("mobile-pane-changes");
        assert!(ui.has("right-panel"));
        assert!(!ui.has("conversation"));
        ui.press("panel-back");
        assert!(ui.has("conversation"));
        ui.command("navigation.forward");
        assert!(ui.has("right-panel"));
        ui.back();
        assert!(!ui.has("right-panel"));
        assert!(ui.has("conversation"));

        resize(&mut ui, SCREEN_WIDE);
        ui.press("thread-panel-toggle");
        assert!(ui.has("right-panel"));
        assert!(ui.has("conversation"));
        resize(&mut ui, SCREEN_COMPACT);
        assert!(ui.has("right-panel"));
        assert!(!ui.has("conversation"));
        resize(&mut ui, SCREEN_WIDE);
        assert!(ui.has("right-panel"));
        assert!(ui.has("conversation"));
        ui.press("thread-panel-toggle");
        assert!(!ui.has("right-panel"));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn settings_history_keeps_the_current_form_and_restores_search_focus() {
    let (models, _) = fixture_models(mock([]));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.command("octoii.settings");
        ui.press("settings-accounts");
        assert!(ui.has("settings-account-system-default"));
        ui.press("settings-workspaces");
        assert!(ui.has("settings-browse-workspace"));
        ui.back();
        assert!(ui.has("settings-account-system-default"));
        assert_eq!(ui.snapshot().focus, Some(ui.node("settings-search").target));
        ui.command("navigation.forward");
        assert!(ui.has("settings-browse-workspace"));
        ui.press("settings-close");
        assert!(!ui.has("settings"));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn sidebar_visibility_follows_the_viewport_at_launch_and_on_resize() {
    let (models, model) = fixture_models(mock([]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Compact route", None).await;
        let mut compact = Ui::launch(runtime.clone(), SCREEN_COMPACT);
        assert!(compact.has("mobile-root-scaffold"));
        assert!(compact.has("sidebar"));
        assert!(!compact.has("sidebar-drawer"));
        compact.press(&sidebar_id(&thread));
        compact.wait_for_title("Compact route").await;
        assert!(!compact.has("sidebar"));
        compact.press("show-sidebar");
        assert!(compact.has("mobile-root-scaffold"));
        assert!(compact.has("sidebar"));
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
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Compact route").await;
        resize(&mut ui, SCREEN_COMPACT);
        assert!(!ui.has("sidebar"));
        assert!(!ui.has("sidebar-drawer"));
        ui.press("show-sidebar");
        assert!(ui.has("mobile-root-scaffold"));
        assert!(ui.has("sidebar"));
        resize(&mut ui, SCREEN_WIDE);
        assert!(ui.has("sidebar"));
        assert!(!ui.has("mobile-root-scaffold"));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn sidebar_keyboard_previews_one_projected_sequence_and_clears_search() {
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

        ui.press("sidebar-filter-toggle");
        ui.replace_text("sidebar-search", "no matching thread");
        assert!(ui.has("sidebar-empty"));
        ui.press("sidebar-search-clear");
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
async fn flat_sidebar_keeps_settings_host_status_and_automations_reachable() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Release schedule", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);

        assert_eq!(ui.width("sidebar-shell"), 244.0);
        assert!(ui.has("sidebar-collapse"));
        assert!(ui.has("sidebar-new-thread"));
        assert!(!ui.has("sidebar-search"));
        assert!(ui.has("sidebar-filter-toggle"));
        assert!(!ui.has("sidebar-filters"));
        ui.press("sidebar-filter-toggle");
        assert!(ui.has("sidebar-search"));
        ui.press("sidebar-filter-toggle");
        assert!(!ui.has("sidebar-search"));

        runtime
            .schedule_watch(
                &thread,
                Duration::from_secs(3600),
                "Check the release".into(),
            )
            .await
            .unwrap();
        ui.press("sidebar-settings");
        ui.wait_for_node("settings").await;
        ui.press("settings-close");
        ui.press("sidebar-commands");
        ui.wait_for_node("command-palette-search").await;
        ui.text("Automations");
        ui.key(Key::Enter, Modifiers::empty());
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
async fn sidebar_filter_seeds_add_and_pins_selected_threads() {
    let (models, model) = fixture_models(mock([]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let checkout = git_workspace(profile.parent().unwrap());
        let workspace = runtime.register_workspace(checkout.clone()).await.unwrap();
        let project = create_thread(&runtime, &model, "Project follow-up", Some(checkout)).await;
        let personal = create_thread(&runtime, &model, "Personal follow-up", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.wait_for_node(&format!("sidebar-workspace-{}", workspace.id))
            .await;
        assert!(ui.has(&sidebar_id(&personal)));
        assert!(!ui.has("sidebar-thread-project"));
        ui.press(&format!("sidebar-workspace-new-{}", workspace.id));
        ui.wait_for("Workspace add preselects the workspace", |tree| {
            let Some(picker) = node(tree, "new-thread-workspace") else {
                return false;
            };
            let Some(page) = node(tree, "new-thread-page") else {
                return false;
            };
            tree.nodes.iter().any(|item| {
                if !item.shown || item.text.as_deref() != Some(workspace.name.as_str()) {
                    return false;
                }
                let mut parent = item.parent;
                while let Some(target) = parent {
                    if target == picker.target || target == page.target {
                        return true;
                    }
                    parent = tree
                        .nodes
                        .iter()
                        .find(|node| node.target == target)
                        .and_then(|node| node.parent);
                }
                false
            })
        })
        .await;
        ui.press("sidebar-group-toggle");
        ui.wait_for_node("sidebar-thread-project").await;
        ui.press(&sidebar_id(&project));
        ui.wait_for_title("Project follow-up").await;
        ui.key(Key::Char('p'), Modifiers::META | Modifiers::SHIFT);
        ui.wait_for_node("sidebar-section-pinned").await;
        open_thread_menu(&mut ui, &project);
        ui.press(&format!("sidebar-pin-{project}"));
        assert!(!ui.has("sidebar-section-pinned"));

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
            |tree| node(tree, &thread_row).is_some(),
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
        assert!(has_text(&tree, "Views"));
        assert!(node(&tree, "command-palette-option-panel/changes").is_some());
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_node("panel-changes").await;
        assert!(!ui.has("command-palette"));

        let opener = ui.node(&sidebar_id(&thread)).target;
        ui.act(
            opener,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        ui.key(Key::Char('k'), Modifiers::META);
        let tree = ui.snapshot();
        assert!(has_text(&tree, "Recent"));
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
        ui.wait_for_node("command-palette-option-back").await;
        let tree = ui.snapshot();
        assert!(has_text(&tree, "Workspace"));
        assert_eq!(tree.focus, Some(ui.node("command-palette-search").target));
        assert_eq!(tree.editor.unwrap().value.as_deref(), Some(""));
        ui.key(Key::PageDown, Modifiers::empty());
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_node("command-palette-option-select-workspace")
            .await;
        assert!(!ui.has("command-palette-option-back"));
        ui.key(Key::Escape, Modifiers::empty());
        assert!(!ui.has("command-palette"));
        assert_eq!(ui.snapshot().focus, Some(opener));

        ui.key(Key::Char('k'), Modifiers::META);
        ui.text("new thread in workspace");
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_node("command-palette-option-back").await;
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
        assert!(has_text(&tree, "Recent"));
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

#[tokio::test]
async fn thread_history_shortcuts_waiting_filter_and_palette_info() {
    let (models, model) = fixture_models(mock([]));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let first = create_thread(&runtime, &model, "Parent Alpha", None).await;
        let second = create_thread(&runtime, &model, "Sibling Beta", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);

        ui.press(&sidebar_id(&first));
        ui.wait_for_title("Parent Alpha").await;
        ui.press(&sidebar_id(&second));
        ui.wait_for_title("Sibling Beta").await;

        ui.key(Key::Char('['), Modifiers::META);
        ui.wait_for_title("Parent Alpha").await;
        ui.key(Key::Char(']'), Modifiers::META);
        ui.wait_for_title("Sibling Beta").await;

        ui.key(Key::Char('.'), Modifiers::META);
        assert!(!ui.has(&sidebar_id(&first)));
        assert!(!ui.has(&sidebar_id(&second)));
        ui.key(Key::Char('.'), Modifiers::META);
        ui.wait_for_node(&sidebar_id(&first)).await;

        ui.key(Key::Char('k'), Modifiers::META);
        ui.wait_for_node("command-palette-search").await;
        ui.text("Thread info");
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for("thread debug info page opens", |tree| {
            has_text(tree, &format!("ID: {second}"))
        })
        .await;
        ui.key(Key::Escape, Modifiers::empty());

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}
