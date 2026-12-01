use super::*;
use octara::{
    HostCommand,
    prelude::{Answer, Ask, Checked, Rect, WindowViewport},
};
use octoii_core::agent::{
    AutomationRunOutcome, AutomationRunStatus, AutomationState, WatchRecord, WatchTrigger,
};

#[tokio::test]
async fn app_launch_at_login_requires_an_explicit_setting_change() {
    let (models, _) = fixture_models(mock([]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let platform = Arc::new(FixturePlatform {
            notification_profile: Some("fixture-profile".into()),
            ..FixturePlatform::default()
        });
        let mut ui = Ui::launch_on(runtime.clone(), SCREEN_WIDE, platform);
        ui.press("sidebar-settings");
        ui.wait_for("app launch at login is off", |tree| {
            node(tree, "desktop-launch-at-login").and_then(|item| item.checked)
                == Some(Checked::Unchecked)
        })
        .await;

        ui.press("desktop-launch-at-login");
        ui.wait_for("app launch at login is on", |tree| {
            node(tree, "desktop-launch-at-login").and_then(|item| item.checked)
                == Some(Checked::Checked)
        })
        .await;
        ui.press("desktop-launch-at-login");
        ui.wait_for("app launch at login is off again", |tree| {
            node(tree, "desktop-launch-at-login").and_then(|item| item.checked)
                == Some(Checked::Unchecked)
        })
        .await;

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn desktop_creates_pauses_and_resumes_a_durable_automation() {
    let (models, model) =
        fixture_models(mock([assistant_reply("The release checklist is clear.")]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let target = create_thread(&runtime, &model, "Release checklist", None).await;
        let unopened = create_thread(&runtime, &model, "Unopened audit thread", None).await;
        let other_client = connect(&profile).await;
        let at = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 60 * 60 * 1000;
        other_client
            .schedule_automation(
                &unopened,
                "Unopened audit watch".into(),
                "Check the audit status.".into(),
                WatchTrigger::Timer { at },
            )
            .await
            .unwrap();
        assert!(
            !runtime
                .reactive()
                .snapshot()
                .threads
                .contains_key(&unopened)
        );

        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&target));
        ui.wait_for_title("Release checklist").await;
        ui.press("sidebar-commands");
        ui.wait_for_node("command-palette-search").await;
        ui.text("Automations");
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for("the unopened thread's watch", |tree| {
            shows_text(tree, "Unopened audit watch")
        })
        .await;
        assert!(
            !runtime
                .reactive()
                .snapshot()
                .threads
                .contains_key(&unopened)
        );

        ui.press("new-automation");
        ui.press("automation-trigger-option-interval");
        ui.replace_text("automation-name", "Release status");
        ui.replace_text("automation-instructions", "Read the release checklist.");
        ui.replace_text("automation-trigger-value", "60");
        ui.press("create-automation");
        ui.wait_for("the new interval automation", |tree| {
            shows_text(tree, "Release status")
                && shows_text(tree, "Release checklist  ·  Every 60 min")
        })
        .await;

        let reader = ReadProfile::open(&profile).await.unwrap();
        let created = only_watch(&reader, &target).await;
        assert_eq!(created.state, AutomationState::Scheduled);
        assert_eq!(created.name(), "Release status");
        assert_eq!(created.reason, "Read the release checklist.");
        let WatchTrigger::Interval { at, every_ms } = created.trigger else {
            panic!("expected an interval in the durable watch");
        };
        assert_eq!(every_ms.get(), 60 * 60 * 1000);

        let pause = format!("automation-{}-pause", created.id);
        let resume = format!("automation-{}-resume", created.id);
        ui.press(&pause);
        ui.wait_for_node(&resume).await;
        assert_eq!(
            only_watch(&reader, &target).await.state,
            AutomationState::Paused
        );

        ui.press(&resume);
        ui.wait_for_node(&pause).await;
        let resumed = only_watch(&reader, &target).await;
        assert_eq!(resumed.id, created.id);
        assert_eq!(resumed.state, AutomationState::Scheduled);
        assert_eq!(resumed.trigger.deadline(), Some(at));

        ui.press(&format!("automation-{}-run-now", created.id));
        let last_run = format!("automation-{}-last-run", created.id);
        ui.wait_for("the successful automation run", |tree| {
            node(tree, &last_run).is_some_and(|row| {
                row.text
                    .as_deref()
                    .is_some_and(|status| status.starts_with("Last run · Succeeded"))
            })
        })
        .await;
        let run = only_watch(&reader, &target).await.automation.unwrap().last_run.unwrap();
        assert_eq!(run.status, AutomationRunStatus::Finished(AutomationRunOutcome::Succeeded));
        assert!(reader.history(&target).await.unwrap().iter().any(|(_, event)| {
            matches!(event, ThreadEvent::AssistantTurn(reply) if reply.text == "The release checklist is clear.")
        }));

        ui.close();
        other_client.shutdown().await.unwrap();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn desktop_settings_previews_edits_and_deletes_a_saved_skill() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press("sidebar-settings");
        ui.press("settings-extensions");
        ui.wait_for("Skills & MCP settings", |tree| {
            shows_text(tree, "Skills") && shows_text(tree, "MCP servers")
        })
        .await;

        ui.press("new-skill");
        ui.replace_text("skill-name", "Release checklist");
        ui.replace_text("skill-instructions", "Review the release notes.");
        ui.press("save-skill");
        ui.wait_for("the saved skill", |tree| {
            shows_text(tree, "Release checklist") && node(tree, "save-skill").is_none()
        })
        .await;

        let skills = runtime.skills().await.unwrap();
        let [saved] = skills.as_slice() else {
            panic!("expected one durable skill");
        };
        let id = &saved.id;
        assert_eq!(saved.body, "Review the release notes.");

        ui.press(&format!("skill-{id}-trigger"));
        ui.wait_for("the skill instructions preview", |tree| {
            shows_text(tree, "Review the release notes.")
        })
        .await;
        ui.press(&format!("skill-{id}-edit"));
        ui.replace_text("skill-name", "Release review");
        ui.replace_text("skill-instructions", "Check the signed release artifacts.");
        ui.press("save-skill");
        ui.wait_for("the edited skill and preview", |tree| {
            shows_text(tree, "Release review")
                && shows_text(tree, "Check the signed release artifacts.")
        })
        .await;

        let skills = runtime.skills().await.unwrap();
        let [edited] = skills.as_slice() else {
            panic!("expected the edited durable skill");
        };
        assert_eq!(&edited.id, id);
        assert_eq!(edited.title, "Release review");
        assert_eq!(edited.body, "Check the signed release artifacts.");

        ui.press(&format!("skill-{id}-delete"));
        ui.press(&format!("skill-{id}-confirm-delete"));
        ui.wait_for("the empty skills list", |tree| {
            shows_text(tree, "No saved skills")
        })
        .await;
        assert!(runtime.skills().await.unwrap().is_empty());

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn settings_search_reveals_and_focuses_the_exact_setting() {
    let (models, _) = fixture_models(mock([]));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.tap("composer");
        let opener = ui.snapshot().focus;
        ui.command("octoii.settings");

        let tree = ui.snapshot();
        let window = ui.runtime_window();
        let bounds = |id| {
            let target = node(&tree, id).unwrap().target;
            let rect = window.devtools_node_bounds(target.node().unwrap()).unwrap();
            (target, rect)
        };
        let (_, pane) = bounds("settings-scroll");
        let (font, control) = bounds("appearance-ui-font");
        let point = point(control.x + control.w / 2.0, control.y + control.h / 2.0);
        assert!(pane.contains(point));
        assert_eq!(window.hit_test(point).unwrap().action, Some(font));

        let navigation = ui.node("settings-sections").target;
        let categories = tree
            .nodes
            .iter()
            .filter(|item| item.parent == Some(navigation))
            .filter_map(|item| item.test_id.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            categories,
            [
                "settings-general",
                "settings-models",
                "settings-accounts",
                "settings-workspaces",
                "settings-extensions",
                "settings-secrets",
            ]
        );
        ui.replace_text("settings-search", "code font");
        assert!(ui.has("find-setting-code-font"));
        ui.key(Key::Enter, Modifiers::empty());
        assert_eq!(
            ui.snapshot().focus,
            Some(ui.node("setting-code-font").target)
        );

        ui.replace_text("settings-search", "missing setting");
        assert!(shows_text(&ui.snapshot(), "No results"));
        ui.press("settings-search-clear");
        assert!(ui.has("settings-models"));

        ui.replace_text("settings-search", "System Default");
        ui.press("find-setting-accounts");
        assert!(ui.has("settings-account-system-default"));
        assert_eq!(
            ui.snapshot().focus,
            Some(ui.node("setting-accounts").target)
        );

        ui.press("settings-close");
        assert_eq!(ui.snapshot().focus, opener);
        ui.command("octoii.settings.accounts");
        assert!(ui.has("settings-account-system-default"));
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn settings_share_the_editor_and_leave_guard_across_widths() {
    let (models, _) = fixture_models(mock([]));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.command("octoii.settings");
        ui.press("settings-extensions");
        ui.press("new-skill");
        ui.replace_text("skill-instructions", "Unsaved instructions");
        let field = ui.node("skill-instructions").target;

        let viewport = ui.snapshot().viewport;
        ui.dispatch(Input::Host(HostReply::ViewportChanged(WindowViewport {
            size: SCREEN_COMPACT,
            ..viewport
        })));
        assert_eq!(ui.node("skill-instructions").target, field);
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some("Unsaved instructions")
        );

        ui.back();
        answer_discard_prompt(&mut ui, 0);
        assert_eq!(ui.snapshot().focus, Some(field));
        assert_eq!(ui.node("skill-instructions").target, field);

        let close = ui.node("settings-close").target;
        let bounds = ui
            .driver
            .app()
            .runtime()
            .window(ui.window)
            .unwrap()
            .devtools_node_bounds(close.node().unwrap())
            .unwrap();
        let pos = point(bounds.x + bounds.w / 2.0, bounds.y + bounds.h / 2.0);
        assert!(
            Rect::new(0.0, 0.0, SCREEN_COMPACT.width, SCREEN_COMPACT.height).contains(pos),
            "close target {bounds:?} is outside the compact viewport"
        );
        ui.act(
            close,
            AgentAction::Tap {
                pos,
                modifiers: Modifiers::empty(),
            },
        );
        answer_discard_prompt(&mut ui, 0);
        assert_eq!(ui.snapshot().focus, Some(field));
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some("Unsaved instructions")
        );

        ui.key(Key::Escape, Modifiers::empty());
        answer_discard_prompt(&mut ui, 1);
        assert!(!ui.has("settings"));
        assert!(runtime.skills().await.unwrap().is_empty());

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

fn answer_discard_prompt(ui: &mut Ui, option: usize) {
    let id = ui
        .driver
        .take_host_commands()
        .iter()
        .find_map(|command| match command {
            HostCommand::Ask {
                id,
                ask: Ask::Prompt { message, .. },
                ..
            } if message == "Discard unsaved changes?" => Some(*id),
            _ => None,
        })
        .expect("settings should use the shared discard prompt");
    ui.dispatch(Input::Host(HostReply::AskAnswer {
        id,
        answer: Answer::Prompt(Some(option)),
    }));
}

async fn only_watch(reader: &ReadProfile, id: &str) -> WatchRecord {
    let mut threads = reader.watched_threads().await.unwrap();
    let matching = threads
        .iter_mut()
        .find(|entry| entry.thread.id == id)
        .unwrap();
    assert_eq!(matching.watches.len(), 1);
    matching.watches.pop().unwrap()
}

fn shows_text(tree: &TreeSnapshot, text: &str) -> bool {
    tree.nodes.iter().any(|node| {
        node.shown && (node.text.as_deref() == Some(text) || node.label.as_deref() == Some(text))
    })
}
