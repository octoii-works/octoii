use octara::HostCommand;
use octoii_core::view::{ViewAnchor, ViewKind, ViewRef};

use super::*;

impl Ui {
    fn follow_link(&mut self, href: &str) {
        self.snapshot();
        let target = self
            .link_target(href)
            .unwrap_or_else(|| panic!("missing link {href:?}"));
        self.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        self.key(Key::Enter, Modifiers::empty());
    }
}

#[tokio::test]
async fn markdown_links_peek_inline_promote_files_and_leave_https_to_the_host() {
    let reply = "[First line](notes.txt:2), [Next line](notes.txt#L4), and [Documentation](https://example.invalid/docs).\n\nSee ./Cargo.toml#L10-L20 and src/lib.rs#L12-L30.";
    let (models, model) = fixture_models(mock([assistant_reply(reply)]));
    with_daemon(models, move |profile| async move {
        let workspace = changed_workspace(
            profile.parent().unwrap(),
            "notes.txt",
            "alpha\nbravo\ncharlie\ndelta\necho\n",
            "alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot\n",
        );
        fs::write(
            workspace.join("Cargo.toml"),
            (1..=35)
                .map(|n| format!("# config {n}\n"))
                .collect::<String>(),
        )
        .unwrap();
        fs::create_dir(workspace.join("src")).unwrap();
        fs::write(
            workspace.join("src/lib.rs"),
            (1..=35)
                .map(|n| format!("// source {n}\n"))
                .collect::<String>(),
        )
        .unwrap();
        fixture_git(&workspace, &["add", "Cargo.toml", "src/lib.rs"]);
        fixture_commit(&workspace, "Add line link fixtures");
        let runtime = connect(&profile).await;
        let thread =
            create_thread(&runtime, &model, "Open a workspace link", Some(workspace)).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Open a workspace link").await;
        ui.send("Show the workspace links").await;
        ui.wait_for_link("notes.txt:2").await;
        ui.tap_link("notes.txt:2", Modifiers::empty());
        ui.wait_for_node("thread-inline-peek").await;
        assert!(!ui.has("right-panel"));
        ui.wait_for("the file excerpt", |tree| has_text(tree, "bravo"))
            .await;
        ui.press("thread-inline-peek-open-panel");
        ui.wait_for("Files selects the first link's line", |tree| {
            node(tree, "panel-files").is_some()
                && text_of(tree, "panel-file-selection") == Some("Line 2")
                && node(tree, "panel-file-line-2").is_some()
        })
        .await;
        ui.press("panel-hide");
        ui.tap_link("notes.txt#L4", Modifiers::META);
        assert!(!ui.has("thread-inline-peek"));
        ui.wait_for("Command-click repositions the already-open file", |tree| {
            text_of(tree, "panel-file-selection") == Some("Line 4")
                && node(tree, "panel-file-line-4").is_some()
        })
        .await;
        ui.press("panel-hide");
        let config = "octoii-file://./Cargo.toml#L10-L20";
        let source = "octoii-file://src/lib.rs#L12-L30";
        ui.wait_for_link(config).await;
        ui.tap_link(config, Modifiers::empty());
        ui.wait_for_node("thread-inline-peek").await;
        assert!(!ui.has("right-panel"));
        ui.wait_for("the config range is available in Quick-Peek", |tree| {
            has_text(tree, "# config 10")
        })
        .await;
        ui.tap_link(source, Modifiers::CTRL);
        assert!(!ui.has("thread-inline-peek"));
        ui.wait_for("Control-click opens the source range", |tree| {
            node(tree, "panel-files").is_some()
                && text_of(tree, "panel-file-selection") == Some("Lines 12–30")
                && node(tree, "panel-file-line-12").is_some()
        })
        .await;
        ui.audit("highlighted file range");
        assert!(
            !ui.driver
                .take_host_commands()
                .iter()
                .any(|command| matches!(command, HostCommand::OpenUrl { .. }))
        );

        ui.follow_link("https://example.invalid/docs");
        assert!(
            ui.driver
                .take_host_commands()
                .iter()
                .any(|command| matches!(command,
                    HostCommand::OpenUrl { url } if url == "https://example.invalid/docs"
                ))
        );
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn desktop_selects_threads_and_manages_panel_tabs() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let workspace = git_workspace(profile.parent().unwrap());
        let planner =
            create_thread(&runtime, &model, "Release planner", Some(workspace.clone())).await;
        let notes = create_thread(&runtime, &model, "Architecture notes", Some(workspace)).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);

        assert!(ui.has("new-thread-page"));
        assert_eq!(ui.runtime_window().presentation().title.as_ref(), "Octoii");
        ui.press(&sidebar_id(&planner));
        ui.wait_for_title("Release planner").await;
        assert_eq!(
            ui.runtime_window().presentation().title.as_ref(),
            "Release planner — Octoii"
        );
        ui.wait_for_node("thread-details-float").await;
        ui.wait_for_node("thread-transcript").await;
        let shell = ["thread-header", "composer-card", "thread-details-float"];
        let shell_nodes = shell.map(|id| ui.node(id).target.node().unwrap());
        let transcript = ui.node("thread-transcript").target.node().unwrap();
        let notes_title = format!("sidebar-thread-title-{notes}");
        let notes_actions = format!("sidebar-thread-actions-{notes}");
        let title_width = ui.width(&notes_title);
        assert!(!ui.has(&notes_actions));
        let notes_target = ui.node(&sidebar_id(&notes)).target;
        ui.act(
            notes_target,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        ui.wait_for_node(&notes_actions).await;
        assert_eq!(ui.width(&notes_title), title_width);
        ui.press(&sidebar_id(&notes));
        ui.wait_for_title("Architecture notes").await;
        ui.wait_for_node("thread-transcript").await;
        assert_eq!(
            shell.map(|id| ui.node(id).target.node().unwrap()),
            shell_nodes
        );
        assert_ne!(
            ui.node("thread-transcript").target.node().unwrap(),
            transcript
        );
        assert_eq!(
            ui.runtime_window().presentation().title.as_ref(),
            "Architecture notes — Octoii"
        );
        ui.key(Key::Char('k'), Modifiers::META);
        ui.node("command-palette-search");
        ui.text("Release planner");
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_title("Release planner").await;
        assert!(!ui.has("command-palette"));

        ui.wait_for_node("thread-details-float").await;
        assert!(ui.has("thread-details-float"));
        assert!(!ui.has("thread-details-popover"));
        ui.press("thread-details-close");
        assert!(!ui.has("thread-details-float"));
        ui.press("thread-details");
        assert!(ui.has("thread-details-float"));
        ui.press("thread-details-close");

        ui.press("sidebar-peers");
        let connected = format!("Local socket connected · PID {}", std::process::id());
        ui.wait_for("daemon footer shows the running daemon's PID", |tree| {
            text_of(tree, "sidebar-daemon-status") == Some(&connected)
        })
        .await;
        assert!(ui.has("sidebar-peers-popover"));
        ui.key(Key::Escape, Modifiers::empty());
        assert!(!ui.has("sidebar-peers-popover"));

        ui.press("thread-panel-toggle");
        assert!(ui.has("panel-empty"));
        ui.press("panel-new-tab");
        ui.press("panel-open-files");
        assert!(ui.has("panel-files"));
        ui.press("panel-new-tab");
        ui.press("panel-open-changes");
        assert!(ui.has("panel-tab-files"));
        assert!(ui.has("panel-changes"));

        let sidebar_width = ui.width("sidebar-shell") + ui.width("sidebar-splitter");
        let conversation = ui.node("conversation").target.node().unwrap();
        let splitter = ui.node("panel-splitter").target;
        let split_width = ui.width("right-panel");
        assert_eq!(ui.width("panel-splitter"), 8.0);
        assert_eq!(
            ui.width("conversation"),
            SCREEN_WIDE.width - sidebar_width - 8.0 - split_width
        );
        ui.act(
            splitter,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        ui.key(Key::Left, Modifiers::empty());
        assert_eq!(ui.width("right-panel"), split_width + 8.0);
        ui.key(Key::Right, Modifiers::empty());
        assert_eq!(ui.width("right-panel"), split_width);
        ui.press("panel-fill");
        assert!(!ui.has("conversation"));
        assert!(!ui.has("panel-splitter"));
        assert_eq!(ui.width("right-panel"), SCREEN_WIDE.width - sidebar_width);
        ui.press("panel-fill");
        assert_eq!(ui.node("conversation").target.node(), Some(conversation));
        assert_eq!(ui.width("right-panel"), split_width);

        ui.press("panel-tab-files");
        assert!(ui.has("panel-files"));
        assert!(!ui.has("panel-changes"));
        ui.press("panel-close-files");
        assert!(!ui.has("panel-tab-files"));
        assert!(ui.has("panel-changes"));
        ui.press("panel-close-changes");
        assert!(ui.has("panel-empty"));
        let pane = ui.node("right-panel").target.node().unwrap();
        ui.press("panel-hide");
        assert!(!ui.has("right-panel"));
        assert_eq!(ui.runtime_window().tree().test_ids("right-panel"), &[pane]);
        ui.dispatch(Input::Host(HostReply::MenuCommand {
            name: "octoii.changes".into(),
            chord: None,
        }));
        assert_eq!(ui.node("right-panel").target.node(), Some(pane));
        assert!(ui.has("panel-changes"));
        ui.press("panel-hide");

        ui.dispatch(Input::Host(HostReply::MenuCommand {
            name: "octoii.settings".into(),
            chord: None,
        }));
        ui.wait_for_node("settings").await;
        assert!(ui.has("settings-search"));
        assert!(ui.has("appearance-system"));
        assert!(ui.has("conversation"));
        ui.press("settings-close");
        assert!(!ui.has("settings"));
        ui.wait_for_title("Release planner").await;

        let notes_id = sidebar_id(&notes);
        let menu = format!("sidebar-thread-menu-{notes}");
        assert!(!ui.has(&menu));
        let target = ui.node(&notes_id).target;
        ui.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::ShowContextMenu,
            },
        );
        ui.wait_for_node(&menu).await;
        ui.press(&format!("sidebar-settle-{notes}"));
        ui.wait_for_node("sidebar-settled-toggle").await;
        assert!(!ui.has(&notes_id));
        ui.press("sidebar-settled-toggle");
        let target = ui.node(&notes_id).target;
        ui.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::ShowContextMenu,
            },
        );
        ui.press(&format!("sidebar-restore-{notes}"));
        ui.wait_for("the restored thread returns to the active list", |tree| {
            node(tree, &notes_id).is_some() && node(tree, "sidebar-settled-toggle").is_none()
        })
        .await;

        ui.tap("sidebar-search");
        ui.text("Architecture");
        ui.wait_for("sidebar search narrows the thread list", |tree| {
            node(tree, &sidebar_id(&notes)).is_some() && node(tree, &sidebar_id(&planner)).is_none()
        })
        .await;
        ui.press("sidebar-search-clear");
        assert!(ui.has(&sidebar_id(&planner)));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn compact_changes_notes_send_exact_view_reference_without_using_the_draft() {
    let (models, model) = fixture_models(mock([assistant_reply("Comment received.")]));
    with_daemon(models, move |profile| async move {
        let workspace = git_workspace(profile.parent().unwrap());
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Review this change", Some(workspace)).await;
        let diff = runtime.workspace_diff(&thread, DiffScope::Uncommitted).await.unwrap();
        let (old, new) = (diff.old.unwrap(), diff.new.unwrap());
        let mut ui = Ui::launch(runtime.clone(), SCREEN_COMPACT);

        assert!(!ui.has("sidebar"));
        ui.press("show-sidebar");
        assert!(ui.has("sidebar-drawer"));
        ui.press(&sidebar_id(&thread));
        assert!(!ui.has("sidebar-drawer"));
        ui.wait_for_title("Review this change").await;
        ui.press("thread-details");
        assert!(ui.has("thread-details-popover"));
        assert!(!ui.has("thread-details-float"));
        ui.press("thread-details-close");
        assert!(!ui.has("thread-details-popover"));

        ui.press("thread-changes");
        assert_eq!(ui.width("right-panel"), SCREEN_COMPACT.width);
        assert!(!ui.has("conversation"));
        assert!(!ui.has("panel-fill"));
        ui.back();
        assert!(!ui.has("right-panel"));
        assert!(ui.has("conversation"));
        ui.replace_text("composer", "Separate unsent draft");
        ui.press("thread-changes");
        ui.wait_for_node("panel-diff-jump").await;
        ui.press("panel-diff-jump");
        ui.wait_for_node("panel-diff-file-notes.txt").await;
        ui.press("panel-diff-file-notes.txt");
        ui.wait_for("Jump to File finishes closing", |tree| {
            node(tree, "panel-diff-jump-drawer").is_none()
        }).await;
        let line = "panel-diff-line-unified-2";
        ui.wait_for_node(line).await;
        assert_eq!(ui.node("panel-diff-annotate-unified-2").label.as_deref(), Some("Comment on new line 1"));
        let theme = octoii_ui::theme::ThemeSettings::default()
            .theme(octoii_ui::theme::ThemeVariant::Light);
        let [r, g, b, _] = theme.get(octara::prelude::ColorToken::Surface).components;
        let [tr, tg, tb, _] = theme.get(octoii_ui::theme::DIFF_ADDED).components;
        let tint = octara::prelude::Color::new([
            r + (tr - r) * 0.16,
            g + (tg - g) * 0.16,
            b + (tb - b) * 0.16,
            1.0,
        ]);
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.visual(tree.test_ids(line)[0]).background, Some(tint));
        ui.press("panel-diff-annotate-unified-2");
        ui.node("panel-diff-comment-input");
        ui.text("Clarify these notes.");
        ui.press("panel-diff-comment-add");

        assert!(ui.has("right-panel"));
        ui.press("panel-diff-notes");
        ui.press("panel-diff-notes-send");
        ui.press("panel-back");
        assert!(!ui.has("right-panel"));
        assert!(!ui.has("composer-view-ref-0"));
        let composer = ui.node("composer").target;
        ui.act(composer, AgentAction::Accessibility { action: A11yAction::Focus });
        assert_eq!(ui.snapshot().editor.and_then(|editor| editor.value).as_deref(), Some("Separate unsent draft"));
        ui.wait_for("committed reply", |tree| has_text(tree, "Comment received.")).await;
        let history = ReadProfile::open(&profile).await.unwrap().history(&thread).await.unwrap();
        let expected = ViewRef {
            view_id: "diff:notes.txt".into(),
            kind: ViewKind::Diff,
            anchor: ViewAnchor::Lines { start: 1, end: 1 },
            evidence: ViewEvidence::Text {
                snippet: format!("notes.txt:1 (new) ({old} → {new})\n+updated notes"),
            },
            note: Some("Clarify these notes.".into()),
        };
        let submitted: Vec<_> = history.iter().filter_map(|(_, event)| match event {
            ThreadEvent::UserMessage { parts, .. } => Some(parts.as_slice()),
            _ => None,
        }).collect();
        assert!(matches!(submitted.as_slice(), [[MessagePart::ViewRef(reference)]] if reference == &expected), "{submitted:?}");

        ui.close();
        runtime.shutdown().await.unwrap();
    }).await;
}
