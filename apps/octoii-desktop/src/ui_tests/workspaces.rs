use octara_picker::{PickFolder, PickedFolder};

use super::*;

#[tokio::test]
async fn workspace_browse_requests_one_native_directory_and_registers_it() {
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
        ui.audit("workspace settings");
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}
