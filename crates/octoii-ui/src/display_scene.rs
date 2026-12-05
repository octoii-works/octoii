use octara::{declarative::ScenePacket, prelude::*};
use octoii_client::ui_os::{ControlledBlock, scene::check_static_packet};
use octoii_core::proc_kernel::BlockKind;

pub(super) fn render(block: &ControlledBlock) -> View {
    match scene_view(block) {
        Some(scene) => vstack().expand().clipped().child(scene).into_view(),
        None => text("Scene unavailable").into_view(),
    }
}

fn scene_view(block: &ControlledBlock) -> Option<View> {
    if !matches!(block.pane.kind, BlockKind::Scene(_)) {
        return None;
    }
    let packet = block.text.as_deref()?;
    check_static_packet(packet).ok()?;
    ScenePacket::parse(packet)
        .and_then(|scene| scene.into_view::<fn(&mut WriteCx<'_>)>(|_| None))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_inspect::HeadlessDriver;
    use octoii_client::ui_os::{BlockPlacement, DisplayCommand};
    use serde_json::json;

    #[test]
    fn mounts_native_scene_nodes_and_rejects_untrusted_host_bindings() {
        let mut block: ControlledBlock = serde_json::from_value(json!({
            "pane": {
                "block": { "session_id": vec![0; 16], "id": vec![0; 16] },
                "kind": { "scene": "metrics" },
                "owner": { "proc_id": vec![0; 16], "instance_gen": 1 },
                "source_cursor": {"volume": vec![0; 16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![0; 32]},
            },
            "title": "Metrics",
            "text": r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"style":{"direction":"column","padding":8,"background":[18,45,89,255]},"children":[{"content":{"kind":"text","value":"Deploys: 27"},"role":"heading"}]}]}"#,
        })).unwrap();
        let display = crate::stage::DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        crate::stage::display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::Open {
                block: block.clone(),
                place: BlockPlacement::Replace,
                focus: false,
                scope: None,
            },
        )
        .unwrap();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(tree.subtree(tree.root()).any(|node| {
            tree.is_shown(node)
                && tree
                    .text(node)
                    .is_some_and(|text| text.text.as_ref() == "Deploys: 27")
                && tree
                    .semantics(node)
                    .is_some_and(|semantics| semantics.role == Some(SemanticRole::Heading))
        }));
        for injected in [r#""press":"approve""#, r#""test_id":"stage-exit""#] {
            block.text = Some(format!(
                r#"{{"format":"octara.scene/1","nodes":[{{"content":{{"kind":"box"}},{injected}}}]}}"#
            ));
            assert!(scene_view(&block).is_none());
        }
    }
}
