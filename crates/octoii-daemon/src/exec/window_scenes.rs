use octoii_core::{CallerPrincipal, GateError, Operation, SessionId};
use octoii_protocol::scene::check_static_packet;
use octoii_protocol::window::{MountedBlock, WindowError};
use serde::Deserialize;
use serde_json::json;

use super::{ExecContext, Result, host_error, window_error};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewOpen {
    title: String,
    content: SceneContent,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SceneContent {
    Scene { packet: String },
}

fn check_scene(title: &str, packet: &str) -> std::result::Result<(), GateError> {
    if title.trim().is_empty() || title.len() > 512 || title.chars().any(char::is_control) {
        return Err(GateError::InvalidRequest("invalid scene title".into()));
    }
    check_static_packet(packet).map_err(|error| GateError::InvalidRequest(error.into()))
}

impl ExecContext {
    pub(super) async fn publish_scene(
        &mut self,
        principal: &CallerPrincipal,
        arguments: &str,
        now_ms: u64,
    ) -> Result<String> {
        let claims = principal.proc_claims().ok_or(GateError::Unauthorized)?;
        let authorize = |state: &ExecContext, now_ms| -> Result<_> {
            state
                .kernel
                .authorize(principal, Operation::UiOpen(claims.session), now_ms)?;
            state
                .kernel
                .authorize(principal, Operation::WriteArtifact(claims.session), now_ms)?;
            state.ensure_session_writer(claims.session)?;
            let session = state
                .kernel
                .session(claims.session)
                .ok_or(GateError::UnknownSession)?;
            let workspace = state
                .kernel
                .workspace(session.workspace)
                .ok_or(GateError::UnknownWorkspace)?;
            let proc = state.kernel.proc(claims.instance)?;
            if proc.session_id != claims.session {
                return Err(GateError::Unauthorized.into());
            }
            Ok((workspace, proc))
        };
        let (checkout, owner) = authorize(self, now_ms)?;
        let args: ViewOpen = serde_json::from_str(arguments)
            .map_err(|_| GateError::InvalidRequest("invalid view.open arguments".into()))?;
        let SceneContent::Scene { packet } = args.content;
        check_scene(&args.title, &packet)?;
        let store = self.store.clone();
        let id = store.write_scene(&owner, args.title, packet).await?;
        if authorize(self, self.clock.now_ms())?.0 != checkout {
            return Err(GateError::StaleWorkspace.into());
        }
        serde_json::to_string(&json!({ "view_id": id, "kind": "scene" })).map_err(host_error)
    }

    pub(super) async fn read_scene(
        &mut self,
        principal: &CallerPrincipal,
        session: SessionId,
        id: &str,
        now_ms: u64,
    ) -> std::result::Result<MountedBlock, WindowError> {
        let authorize = |state: &ExecContext, now_ms| -> std::result::Result<_, WindowError> {
            state
                .kernel
                .authorize(principal, Operation::UiOpen(session), now_ms)?;
            state
                .kernel
                .authorize(principal, Operation::ReadSession(session), now_ms)?;
            state
                .kernel
                .authorize(principal, Operation::ReadArtifact(session), now_ms)?;
            let row = state
                .kernel
                .session(session)
                .ok_or(GateError::UnknownSession)?;
            Ok((row.workspace, state.kernel.workspace(row.workspace)))
        };
        let scope = authorize(self, now_ms)?;
        let store = self.store.clone();
        let (cursor, scene) = store
            .scene_record(session, id)
            .await
            .map_err(window_error)?
            .ok_or(WindowError::UnknownBlock)?;
        if authorize(self, self.clock.now_ms())? != scope {
            return Err(WindowError::PaneChanged);
        }
        let owner = self
            .kernel
            .proc(scene.owner)
            .map_err(|_| WindowError::UnknownBlock)?;
        if owner.session_id != session {
            return Err(WindowError::UnknownBlock);
        }
        check_scene(&scene.title, &scene.packet).map_err(|_| WindowError::UnknownBlock)?;
        Ok(crate::rpc::window::blocks::scene(
            session, id, &cursor, scene,
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::error::DaemonError;
    use std::rc::Rc;

    use octoii_protocol::window::{AnchoredDraft, BlockTarget, CiteRange};
    use {
        octoii_core::{
            AccessMode, BlockKind, BlockRef, Capability, DriverAdmission, ProcClaims, ProcId,
            ProcKind, SpawnRequest,
        },
        octoii_protocol::syscall::{Syscall, SyscallReply},
    };

    use super::{super::ProcManager, *};

    const PACKET: &str = r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"text","value":"Deploys: 27"}}]}"#;

    #[test]
    fn validates_static_packet_shape_bounds_and_octara_style() {
        check_scene("Metrics", PACKET).unwrap();
        let empty_box = json!({ "content": { "kind": "box" } });
        let deep = (1..25).fold(
            empty_box.clone(),
            |child, _| json!({ "content": { "kind": "box" }, "children": [child] }),
        );
        let packet = |nodes| json!({ "format": "octara.scene/1", "nodes": nodes }).to_string();
        for invalid in [
            PACKET.replace("octara.scene/1", "octara.scene/2"),
            r#"{"format":"octara.scene/1","nodes":[]}"#.into(),
            r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"press":"approve"}]}"#.into(),
            r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"style":{"background":"missing_token"}}]}"#.into(),
            r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"style":{"width":999999999}}]}"#.into(),
            format!("{PACKET}{}", " ".repeat(16 * 1024)),
            packet(vec![empty_box; 257]),
            packet(vec![deep]),
        ] {
            assert!(matches!(check_scene("Metrics", &invalid), Err(GateError::InvalidRequest(_))));
        }
    }

    #[test]
    fn scene_round_trips_from_the_proc_gateway_under_session_authority() {
        super::super::test_hub::run_native_fixture(|| async {
            let profile_dir = tempfile::tempdir().unwrap();
            let workspace_dir = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(profile_dir.path()).await.unwrap();
            let socket = profile_dir.path().join(octoii_protocol::rpc::SOCKET_NAME);
            let runtime = ProcManager::open(&profile, socket.clone(), None)
                .await
                .unwrap();
            let runtime = Rc::new(runtime);
            let commands = runtime.start_tool_commands().await.unwrap();
            let human = CallerPrincipal::human_root();
            let SyscallReply::Workspace(workspace) = runtime
                .call(
                    &human,
                    Syscall::WorkspaceRegister {
                        path: workspace_dir.path().into(),
                        id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected workspace")
            };
            let mut sessions = Vec::new();
            for title in ["Scene Session", "Other Session"] {
                let SyscallReply::Session(session) = runtime
                    .call(
                        &human,
                        Syscall::SessionCreate {
                            workspace: workspace.id,
                            title: title.into(),
                        },
                    )
                    .await
                    .unwrap()
                else {
                    panic!("expected Session")
                };
                sessions.push(session.id);
            }
            let session = sessions[0];
            let foreign = sessions[1];
            let owner = {
                let mut state = ExecContext::clone(&runtime.state);
                let (staged, delta) = state
                    .kernel
                    .stage(|next| {
                        let admission = DriverAdmission::native_pty();
                        let staged = next
                            .begin_spawn(
                                &human,
                                session,
                                SpawnRequest {
                                    program: "/bin/sh".into(),
                                    kind: ProcKind::Agent,
                                    access_mode: AccessMode::Full,
                                    ..SpawnRequest::default()
                                },
                                admission,
                                ProcId([42; 16]),
                                runtime.now(),
                            )
                            .unwrap();
                        next.complete_start(staged.instance, admission, runtime.now())
                            .unwrap();
                        Ok(staged)
                    })
                    .unwrap();
                state.publish(delta).await.unwrap();
                staged.instance
            };
            let mut claims = ProcClaims::pty(owner, session, runtime.now() + 30_000);
            let baseline = CallerPrincipal::from_proc_claims(claims.clone());
            let arguments =
                json!({ "title": "Metrics", "content": { "kind": "scene", "packet": PACKET } });
            let script = format!("return await tools.view.open({arguments})");
            let gateway = runtime.tool_gateway(baseline.clone()).await;
            assert!(matches!(
                gateway.execute(&script).await,
                Err(DaemonError::Gate(GateError::Driver(_)))
            ));
            claims.capabilities.insert(Capability::WriteArtifact);
            let gateway = runtime
                .tool_gateway(CallerPrincipal::from_proc_claims(claims.clone()))
                .await;
            assert!(matches!(
                gateway
                    .execute(r#"return await tools.view.open({title: 'Preview', content: {kind: 'file', path: '/tmp/preview.txt'}})"#)
                    .await,
                Err(DaemonError::Gate(GateError::Driver(_)))
            ));
            let reply = gateway.execute(&script).await.unwrap();
            let id = reply["value"]["view_id"].as_str().unwrap().to_owned();
            let target = BlockTarget::Scene(id.clone());
            let block = runtime
                .open_block(&baseline, session, target.clone())
                .await
                .unwrap();
            assert_eq!(block.pane.owner, owner);
            assert_eq!(
                block.pane.block,
                BlockRef::for_kind(session, &BlockKind::Scene(id.clone()))
            );
            assert_eq!(block.text.as_deref(), Some(PACKET));
            assert!(AnchoredDraft::cite(&block, CiteRange { start: 0, end: 1 }).is_none());

            for capability in [
                Capability::OpenView,
                Capability::ReadSession,
                Capability::ReadArtifact,
            ] {
                let mut restricted = claims.clone();
                restricted.capabilities.remove(&capability);
                let restricted = CallerPrincipal::from_proc_claims(restricted);
                assert_eq!(
                    runtime
                        .open_block(&restricted, session, target.clone())
                        .await,
                    Err(WindowError::Gate(GateError::Unauthorized))
                );
            }
            assert_eq!(
                runtime.open_block(&baseline, foreign, target.clone()).await,
                Err(WindowError::Gate(GateError::Unauthorized))
            );
            assert_eq!(
                runtime.open_block(&human, foreign, target.clone()).await,
                Err(WindowError::UnknownBlock)
            );
            commands.close().await.unwrap();
            runtime.shutdown_store().await.unwrap();
            drop(runtime);
            let reopened = ProcManager::open(&profile, socket, None).await.unwrap();
            let persisted = reopened.open_block(&human, session, target).await.unwrap();
            assert_eq!(persisted.pane.block, block.pane.block);
            assert_eq!(persisted.pane.owner, block.pane.owner);
            assert_eq!(persisted.text, block.text);
        });
    }
}
