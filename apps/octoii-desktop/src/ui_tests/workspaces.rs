use octara_modules::picker::{PickFolder, PickedFolder};
use octoii_core::catalog::{WorkspaceColor, WorkspaceMarker};

use super::*;

#[tokio::test]
async fn workspace_settings_register_a_native_directory_and_save_a_marker() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let workspace = profile.parent().unwrap().join("picked-workspace");
        fs::create_dir(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        let picked = workspace.clone();
        ui.driver.stub_module_call::<PickFolder>(move |options| {
            assert_eq!(options.title.as_deref(), Some("Choose workspace folder"));
            assert_eq!(options.directory, None);
            assert_eq!(options.max_bytes, None);
            Ok(PickedFolder::Path(picked.clone().into()))
        });
        ui.command("octoii.settings");
        ui.press("settings-workspaces");
        ui.press("settings-browse-workspace");
        let registered = format!("picked-workspace  ·  {}", workspace.display());
        ui.wait_for("the chosen workspace is registered", |tree| {
            has_text(tree, &registered)
        })
        .await;
        assert!(
            runtime
                .reactive()
                .snapshot()
                .catalog
                .workspaces
                .values()
                .filter_map(|entry| entry.checkout(runtime.device_id()))
                .any(|checkout| Path::new(&checkout.root_path) == workspace)
        );
        ui.wait_for_node("workspace-marker-emoji").await;
        ui.replace_text("workspace-marker-emoji", "two 🚀 emojis 🦊");
        ui.press("workspace-marker-save");
        ui.wait_for_node("workspace-marker-emoji-error").await;
        let snapshot = runtime.reactive().snapshot();
        let registered_workspace = snapshot.catalog.workspaces.values().next().unwrap();
        assert!(registered_workspace.marker.is_empty());
        let workspace_id = registered_workspace.id.clone();
        ui.replace_text("workspace-marker-emoji", "🦊");
        ui.press("workspace-marker-color");
        ui.wait_for_node("workspace-marker-color-option-Teal").await;
        ui.press("workspace-marker-color-option-Teal");
        ui.press("workspace-marker-save");
        let expected = WorkspaceMarker::new("🦊", Some(WorkspaceColor::Teal)).unwrap();
        ui.wait_for("the marker is projected from the catalog", |_| {
            runtime
                .reactive()
                .snapshot()
                .catalog
                .workspaces
                .get(&workspace_id)
                .is_some_and(|workspace| workspace.marker == expected)
        })
        .await;
        let persisted = ReadProfile::open(&profile).await.unwrap();
        assert_eq!(
            persisted.workspace(&workspace_id).await.unwrap().marker,
            expected
        );
        ui.audit("workspace settings");
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}
