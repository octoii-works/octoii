use octara::{declarative::ScenePacket, prelude::*};
use octoii_client::{rpc::MountedBlock, scene::check_static_packet};
use octoii_core::BlockKind;

pub(super) fn render(block: &MountedBlock) -> View {
    match scene_view(block) {
        Some(scene) => vstack().expand().clipped().child(scene).into_view(),
        None => text("Scene unavailable").into_view(),
    }
}

fn scene_view(block: &MountedBlock) -> Option<View> {
    if !matches!(block.pane.kind, BlockKind::Scene(_)) {
        return None;
    }
    packet_view(block.text.as_deref()?)
}

pub(super) fn packet_view(packet: &str) -> Option<View> {
    check_static_packet(packet).ok()?;
    ScenePacket::parse(packet)
        .and_then(|scene| scene.into_view::<fn(&mut WriteCx<'_>)>(|_| None))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_inspect::HeadlessDriver;
    use octoii_client::rpc::{BlockPlacement, WindowCommand};
    use serde_json::json;

    #[test]
    fn mounts_native_scene_nodes_and_rejects_untrusted_host_bindings() {
        let mut block: MountedBlock = serde_json::from_value(json!({
            "pane": {
                "block": { "session_id": octoii_core::SessionId([0; 16]), "id": octoii_core::BlockId([0; 16]) },
                "kind": { "scene": "metrics" },
                "owner": { "proc_id": octoii_core::ProcId([0; 16]), "instance_gen": 1 },
                "source_cursor": {"volume": vec![0; 16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![0; 32]},
            },
            "title": "Metrics",
            "text": r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"style":{"direction":"column","padding":8,"background":[18,45,89,255]},"children":[{"content":{"kind":"text","value":"Deploys: 27"},"role":"heading"}]}]}"#,
        })).unwrap();
        let display = crate::chrome::WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(crate::app(display.clone())).unwrap()[0];
        crate::chrome::display_command(
            &display,
            driver.app_mut(),
            window,
            WindowCommand::Open {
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
        for injected in [r#""press":"approve""#, r#""test_id":"focus-toggle""#] {
            block.text = Some(format!(
                r#"{{"format":"octara.scene/1","nodes":[{{"content":{{"kind":"box"}},{injected}}}]}}"#
            ));
            assert!(scene_view(&block).is_none());
        }
    }
}
