use std::{path::Path, time::Duration};

use crate::peer_mesh::transport::grants::ExecPeerGrant;
use {
    octoii_core::{
        AccessMode, CallerPrincipal, DriverKind, ProcHost, ProcRef, ProcState, PtySize,
        SendReceipt, SessionId, TerminalAttachment, TerminalFrame, TerminalKey, TerminalRole,
        WorkspaceId,
    },
    octoii_protocol::syscall::{RemoteSpawnRequest, Syscall, SyscallReply},
};

use crate::exec::ProcManager;

pub(super) async fn exercise(
    runtime: &ProcManager,
    origin: &crate::LocalProfile,
    receiver: &crate::LocalProfile,
    session: SessionId,
    workspace: WorkspaceId,
    checkout: &Path,
) {
    let principal = CallerPrincipal::human_root();
    let SyscallReply::Spawned(proc) = runtime.call(
        &principal,
        Syscall::SpawnRemote(RemoteSpawnRequest {
            isolation: octoii_core::ProcIsolation::Shared,
            sync_dirty: false,
            session,
            executor: ProcHost::Name("vps".into()),
            checkout: checkout.to_owned(),
            name: Some("attach-pty".into()),
            initial_pty_size: Some(PtySize { cols: 80, rows: 24 }),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "/bin/stty -echo; printf ready; IFS= read -r line; /bin/stty echo; printf 'first:%s\\n' \"$line\"; IFS= read -r line; printf 'second:%s size:%s\\n' \"$line\" \"$(/bin/stty size)\"; IFS= read -r line".into(),
            ],
        }),
    ).await.unwrap() else { panic!("expected a live remote terminal"); };
    assert_eq!(proc.driver, DriverKind::RemoteTerminal);
    assert_eq!(proc.state, ProcState::Running);
    let target: ProcRef = "vps/attach-pty".parse().unwrap();
    let instance = proc.instance();
    let mut controller = runtime
        .attach_remote_terminal(&principal, instance, TerminalRole::Controller)
        .await
        .unwrap()
        .expect("remote controller");
    await_output(&mut controller, runtime, b"ready").await;

    assert!(
        runtime
            .attach_remote_terminal(&principal, instance, TerminalRole::Controller)
            .await
            .is_err()
    );
    let observer = runtime
        .attach_remote_terminal(&principal, instance, TerminalRole::Observer)
        .await
        .unwrap()
        .expect("observer can attach while the controller is active");
    assert!(observer.reply.owner_epoch.is_none());
    assert!(
        runtime
            .call(
                &principal,
                keys(
                    &observer.reply,
                    controller.reply.owner_epoch.unwrap(),
                    b"no\n"
                )
            )
            .await
            .is_err()
    );
    observer.detach(runtime).await;

    let stale = controller.reply.clone();
    let size = PtySize {
        rows: 42,
        cols: 100,
    };
    assert!(matches!(
        runtime
            .call(
                &principal,
                Syscall::Resize {
                    target: stale.target,
                    session: stale.session,
                    attachment_id: stale.attachment_id,
                    attachment_gen: stale.attachment_gen,
                    owner_epoch: stale.owner_epoch.unwrap(),
                    size,
                }
            )
            .await
            .unwrap(),
        SyscallReply::Ack
    ));
    assert_eq!(
        controller.next(runtime).await.unwrap(),
        Some(TerminalFrame::ResyncRequired)
    );
    controller.detach(runtime).await;

    let hidden = runtime
        .call(&principal, send(&target, "hidden\n"))
        .await
        .expect_err("injection must fail with ECHO off");
    assert!(
        hidden.to_string().contains("visible canonical input mode"),
        "{hidden}"
    );
    let mut controller = runtime
        .attach_remote_terminal(&principal, instance, TerminalRole::Controller)
        .await
        .unwrap()
        .expect("controller can reattach after resize");
    assert_eq!(controller.reply.size, size);
    assert!(
        runtime
            .call(
                &principal,
                keys(&stale, stale.owner_epoch.unwrap(), b"stale\n")
            )
            .await
            .is_err()
    );
    assert!(matches!(
        runtime
            .call(
                &principal,
                keys(
                    &controller.reply,
                    controller.reply.owner_epoch.unwrap(),
                    b"ping\n"
                )
            )
            .await
            .unwrap(),
        SyscallReply::Sent(SendReceipt::Written)
    ));

    await_output(&mut controller, runtime, b"first:ping").await;
    let held = runtime
        .call(&principal, send(&target, "control-is-held\n"))
        .await
        .expect_err("injection must fail while a controller is attached");
    assert!(held.to_string().contains("IdentityConflict"), "{held}");

    let attached = controller.reply.clone();
    assert!(matches!(
        runtime
            .call(
                &principal,
                Syscall::Detach {
                    target: attached.target,
                    session: attached.session,
                    attachment_id: attached.attachment_id,
                    attachment_gen: attached.attachment_gen,
                }
            )
            .await
            .unwrap(),
        SyscallReply::Ack
    ));
    controller.detach(runtime).await;
    assert!(matches!(
        runtime
            .call(&principal, send(&target, "pong\r\n"))
            .await
            .unwrap(),
        SyscallReply::Sent(SendReceipt::Written)
    ));
    let controller = runtime
        .attach_remote_terminal(&principal, instance, TerminalRole::Controller)
        .await
        .unwrap()
        .expect("detaching did not stop the child");
    assert_eq!(controller.reply.target, attached.target);
    crate::peer_mesh::transport::grants::revoke_exec_peer(
        receiver,
        origin.host_id(),
        Some(workspace),
    )
    .unwrap();
    assert!(
        runtime
            .call(
                &principal,
                keys(
                    &controller.reply,
                    controller.reply.owner_epoch.unwrap(),
                    b"revoked\n"
                )
            )
            .await
            .is_err()
    );
    controller.detach(runtime).await;
    crate::peer_mesh::transport::grants::grant_exec_peer(
        receiver,
        origin.host_id(),
        origin.agreement_key(),
        ExecPeerGrant {
            workspace,
            generation: 1,
            ceiling: AccessMode::Full,
        },
    )
    .unwrap();

    let mut controller = runtime
        .attach_remote_terminal(&principal, instance, TerminalRole::Controller)
        .await
        .unwrap()
        .expect("restored grant permits a fresh controller");
    await_output(&mut controller, runtime, b"second:pong size:42 100").await;
    let SyscallReply::Terminal(read) = runtime
        .call(
            &principal,
            Syscall::Read {
                target,
                since: None,
                history_lines: 8,
            },
        )
        .await
        .unwrap()
    else {
        panic!("remote PTY read should return a VT screen");
    };
    assert!(read.screen.visible_text.contains("second:pong size:42 100"));
    assert!(!read.screen.visible_text.contains("revoked"));
    assert!(matches!(
        runtime
            .call(
                &principal,
                keys(
                    &controller.reply,
                    controller.reply.owner_epoch.unwrap(),
                    b"exit\n"
                )
            )
            .await
            .unwrap(),
        SyscallReply::Sent(SendReceipt::Written)
    ));
    controller.detach(runtime).await;
}

async fn await_output(
    controller: &mut crate::exec::drivers::remote_terminal::RemoteAttached,
    runtime: &ProcManager,
    expected: &[u8],
) {
    let mut output = controller.reply.ansi.clone();
    tokio::time::timeout(Duration::from_secs(8), async {
        while !output.windows(expected.len()).any(|part| part == expected) {
            match controller.next(runtime).await.unwrap() {
                Some(TerminalFrame::Data { bytes, .. }) => output.extend_from_slice(&bytes),
                Some(TerminalFrame::Metadata(_)) => {}
                other => panic!("terminal output interrupted: {other:?}"),
            }
        }
    })
    .await
    .expect("terminal did not produce the expected output");
}

fn send(target: &ProcRef, text: &str) -> Syscall {
    Syscall::Send {
        target: octoii_core::ProcTarget::Ref(target.clone()),
        text: text.into(),
        artifacts: vec![],
        fresh: false,
        wait: false,
    }
}

fn keys(attachment: &TerminalAttachment, owner_epoch: u64, bytes: &[u8]) -> Syscall {
    Syscall::Keys {
        target: attachment.target,
        session: attachment.session,
        attachment_id: attachment.attachment_id,
        attachment_gen: attachment.attachment_gen,
        owner_epoch,
        keys: vec![TerminalKey::Bytes(bytes.to_vec())],
    }
}
