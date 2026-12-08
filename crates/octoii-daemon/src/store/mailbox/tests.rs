use super::*;
use octoii_core::{AccessMode, AccountSource, ProcKind, ProcState, WorkMode, WorkspaceId};
use octoii_storage::{WorktreeIdentity, WorktreeLeaseState};

const SESSION: SessionId = SessionId([10; 16]);
const TARGET: ProcInstance = ProcInstance {
    proc_id: ProcId([11; 16]),
    instance_gen: 7,
};

fn envelope(seq: u64, source: &str, correlation: String) -> MailboxEnvelope {
    MailboxEnvelope {
        seq,
        to: TARGET.proc_id,
        from: EnvelopeSender::System,
        kind: EnvelopeKind::System {
            event: SystemEvent::Wakeup {
                source: source.into(),
            },
        },
        correlation: Some(correlation),
        body: String::new(),
        artifacts: Vec::new(),
        created_ms: 10,
        consumed_ms: None,
    }
}

#[test]
fn dedicated_turns_preserve_approval_and_occurrence_identity() {
    let occurrence = DispatchId([0x3a; 16]);
    let approval = DispatchId([0x4b; 16]);
    let schedule = octoii_core::schedule::ScheduleId([0x8c; 16]);
    let scheduled = envelope(1, "schedule", format!("{schedule}/{occurrence}"));
    let approved = envelope(2, "approval", approval.to_string());
    assert_eq!(
        MailboxDispatch::new(SESSION, TARGET, vec![scheduled.clone()])
            .unwrap()
            .id,
        occurrence
    );
    assert_eq!(
        MailboxDispatch::new(SESSION, TARGET, vec![approved.clone()])
            .unwrap()
            .id,
        approval
    );
    assert!(MailboxDispatch::new(SESSION, TARGET, vec![scheduled, approved]).is_err());
    assert!(
        MailboxDispatch::new(
            SESSION,
            TARGET,
            vec![envelope(
                1,
                "approval",
                approval.to_string().to_ascii_uppercase()
            )],
        )
        .is_err()
    );
}

#[tokio::test]
async fn exact_reservation_consumes_mail_and_restart_reconciles_without_requeue() {
    let directory = tempfile::tempdir().unwrap();
    let profile = crate::test_profile::init(directory.path()).await.unwrap();
    let mut store = StateStore::open(&profile).await.unwrap();
    store
        .write_session(&SessionRecord {
            id: SESSION,
            workspace: WorkspaceId([12; 16]),
            title: "Mailbox fixture".into(),
            created_ms: 1,
        })
        .await
        .unwrap();
    let proc = ProcRecord {
        id: TARGET.proc_id,
        instance_gen: TARGET.instance_gen,
        session_id: SESSION,
        display_ref: "p1".into(),
        name: None,
        depth: 0,
        budget: Default::default(),
        isolation: Default::default(),
        kind: ProcKind::Agent,
        spawned_by: None,
        host: profile.host_id(),
        driver: DriverKind::Builtin,
        provider_binding: None,
        account_source: AccountSource::Default,
        access_mode: AccessMode::Ask,
        work_mode: WorkMode::Execute,
        state: ProcState::Idle,
        cwd_hint: String::new(),
        created_ms: 1,
        exited_ms: None,
    };
    store
        .commit(
            Volume::Session(SESSION.0),
            vec![put_typed(StoreKey::Proc(proc.id.0).encode(), records::PROC, &proc).unwrap()],
        )
        .await
        .unwrap();
    let original = format!("{}🧪suffix", "a".repeat(MAX_MAILBOX_BODY_BYTES - 2));
    let receipt = store
        .append_mailbox(
            SESSION,
            TARGET,
            MailboxInput {
                from: EnvelopeSender::Human,
                kind: EnvelopeKind::Message,
                body: original.clone(),
                artifacts: Vec::new(),
                correlation: None,
                created_ms: 10,
                effect: None,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(receipt.seq.get(), 1);
    let stored = store.pending_mailbox(SESSION, TARGET).await.unwrap();
    assert_eq!(&stored[0].body, &"a".repeat(MAX_MAILBOX_BODY_BYTES - 2));
    let pointer = stored[0].artifacts[0].content;
    let manifest = store
        .artifact_manifest(SESSION, pointer.digest, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(manifest.owner, TARGET);
    assert_eq!(
        store.artifact_bytes(pointer).unwrap().unwrap(),
        original.as_bytes()
    );

    let mut altered = stored.clone();
    altered[0].body = "substituted body".into();
    let wrong = MailboxDispatch::new(SESSION, TARGET, altered).unwrap();
    assert!(matches!(
        store
            .reserve_dispatch(&proc, "wrong", Some(&wrong), 1, &[])
            .await,
        Err(DaemonError::Store(StoreError::PreconditionFailed { .. }))
    ));
    assert_eq!(
        store.pending_mailbox(SESSION, TARGET).await.unwrap(),
        stored
    );
    assert!(store.dispatch_outcome(&proc, wrong.id).await.is_err());

    let ready = MailboxDispatch::new(SESSION, TARGET, stored).unwrap();
    let dispatch = store
        .reserve_dispatch(&proc, "approved by mailbox route", Some(&ready), 1, &[])
        .await
        .unwrap();
    assert_eq!(dispatch.id, ready.id);
    assert!(
        store
            .pending_mailbox(SESSION, TARGET)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.dispatch_outcome(&proc, ready.id).await.unwrap(), None);
    drop(store);

    let mut store = StateStore::open(&profile).await.unwrap();
    store.reconcile_dispatch(&proc).await.unwrap();
    assert_eq!(
        store.dispatch_outcome(&proc, ready.id).await.unwrap(),
        Some(NoticeKind::Unknown)
    );
    assert!(
        store
            .pending_mailbox(SESSION, TARGET)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .reserve_dispatch(&proc, "same prior effect", Some(&ready), 1, &[])
            .await
            .is_err()
    );

    let child = ProcRecord {
        id: ProcId([13; 16]),
        spawned_by: Some(proc.id),
        state: ProcState::Exited { code: Some(0) },
        ..proc.clone()
    };
    store
        .commit(
            Volume::Session(SESSION.0),
            vec![put_typed(StoreKey::Proc(child.id.0).encode(), records::PROC, &child).unwrap()],
        )
        .await
        .unwrap();
    let patch = Bytes::from_static(b"diff --git a/file b/file\n");
    let lease_host = store
        .volumes
        .acquire_lease(Volume::Session(SESSION.0), LEASE_MS)
        .await
        .unwrap()
        .holder;
    let worktree = WorktreeLease {
        session: SESSION.0,
        proc: child.id.0,
        instance_gen: NonZeroU64::new(child.instance_gen).unwrap(),
        host: lease_host,
        workspace: [12; 16],
        workspace_root: "/fixture/repository".into(),
        workspace_generation: NonZeroU64::new(1).unwrap(),
        workspace_identity: WorktreeIdentity {
            device: 1,
            inode: 11,
        },
        git_identity: WorktreeIdentity {
            device: 1,
            inode: 12,
        },
        checkout_identity: Some(WorktreeIdentity {
            device: 1,
            inode: 13,
        }),
        path: "/fixture/worktree".into(),
        branch: "octoii/wt/fixture".into(),
        base_commit: "a".repeat(40),
        created_ms: 11,
        state: WorktreeLeaseState::Retained {
            published_ms: 12,
            expires_ms: None,
        },
    };
    let mutation = || {
        Some(MailboxWorktreeMutation::Put {
            previous: None,
            next: worktree.clone(),
        })
    };
    let input = || MailboxInput {
        from: EnvelopeSender::System,
        kind: EnvelopeKind::System {
            event: SystemEvent::ChildExited {
                child: child.instance(),
                code: Some(0),
                delivery: Some(Box::new(octoii_core::WorktreeDelivery {
                    branch: "octoii/wt/fixture".into(),
                    worktree_path: "/fixture/worktree".into(),
                    base_commit: "a".repeat(40),
                    head_commit: "b".repeat(40),
                    diff_stat: "1 file changed".into(),
                    patch_artifact: None,
                })),
            },
        },
        body: String::new(),
        artifacts: Vec::new(),
        correlation: Some(child.id.to_string()),
        created_ms: 12,
        effect: Some([51; 32]),
    };
    let appended = store
        .append_mailbox_with_artifact(
            SESSION,
            TARGET,
            input(),
            mutation(),
            (SESSION, patch.clone()),
        )
        .await
        .unwrap();
    assert_eq!(appended.seq.get(), 2);
    let duplicate = store
        .append_mailbox_with_artifact(
            SESSION,
            TARGET,
            input(),
            mutation(),
            (SESSION, patch.clone()),
        )
        .await
        .unwrap();
    assert_eq!(duplicate.seq, appended.seq);
    assert!(!duplicate.appended);
    let pending = store.pending_mailbox(SESSION, TARGET).await.unwrap();
    let [row] = pending.as_slice() else {
        panic!("expected one child exit envelope");
    };
    let EnvelopeKind::System {
        event:
            SystemEvent::ChildExited {
                delivery: Some(delivery),
                ..
            },
    } = &row.kind
    else {
        panic!("expected worktree delivery");
    };
    let pointer = delivery.patch_artifact.as_ref().unwrap().content;
    let manifest = store
        .artifact_manifest(SESSION, pointer.digest, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(manifest.owner, child.instance());
    assert_eq!(
        store.artifact_bytes(pointer).unwrap().unwrap(),
        patch.as_ref()
    );
    let view = store
        .volumes
        .open_view(Volume::Session(SESSION.0))
        .await
        .unwrap();
    let wire = view
        .get(&StoreKey::WorktreeLease(child.id.0).encode())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        WorktreeLease::decode_at(SESSION.0, child.id.0, &wire).unwrap(),
        worktree
    );

    let fork = SessionId([53; 16]);
    store
        .write_session(&SessionRecord {
            id: fork,
            workspace: WorkspaceId([12; 16]),
            title: "Forked child".into(),
            created_ms: 1,
        })
        .await
        .unwrap();
    let forked_child = ProcRecord {
        id: ProcId([54; 16]),
        session_id: fork,
        ..child.clone()
    };
    store
        .commit(
            Volume::Session(fork.0),
            vec![
                put_typed(
                    StoreKey::Proc(forked_child.id.0).encode(),
                    records::PROC,
                    &forked_child,
                )
                .unwrap(),
            ],
        )
        .await
        .unwrap();
    let mut notice = input();
    notice.correlation = Some(forked_child.id.to_string());
    notice.effect = Some([55; 32]);
    let EnvelopeKind::System {
        event: SystemEvent::ChildExited { child, .. },
    } = &mut notice.kind
    else {
        panic!("expected child exit notice");
    };
    *child = forked_child.instance();
    let fork_patch = Bytes::from_static(b"diff --git a/fork b/fork\n");
    store
        .append_mailbox_with_artifact(SESSION, TARGET, notice, None, (fork, fork_patch.clone()))
        .await
        .unwrap();
    let pending = store.pending_mailbox(SESSION, TARGET).await.unwrap();
    let EnvelopeKind::System {
        event:
            SystemEvent::ChildExited {
                delivery: Some(ref delivery),
                ..
            },
    } = pending.last().unwrap().kind
    else {
        panic!("expected forked worktree delivery");
    };
    let artifact = delivery.patch_artifact.as_ref().unwrap();
    assert_eq!(artifact.session_id, SESSION);
    let manifest = store
        .artifact_manifest(SESSION, artifact.content.digest, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(manifest.owner, TARGET);
    assert_eq!(
        store.artifact_bytes(artifact.content).unwrap().unwrap(),
        fork_patch.as_ref()
    );
}
