use std::path::PathBuf;

use octoii_core::{
    ArtifactPointer, BlockReason, DirectProvider, EnvelopeKind, EnvelopeSender,
    truncate_mailbox_body,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::*;

const SESSION: SessionId = SessionId([0x12; 16]);
const OTHER_SESSION: SessionId = SessionId([0x21; 16]);
const HOST: HostId = HostId([0x42; 32]);
const PROC: ProcInstance = ProcInstance {
    proc_id: ProcId([0x26; 16]),
    instance_gen: 7,
};
const CHILD: ProcInstance = ProcInstance {
    proc_id: ProcId([0x38; 16]),
    instance_gen: 2,
};

fn artifact(session_id: SessionId) -> ArtifactLink {
    ArtifactLink {
        session_id,
        title: "Review notes".into(),
        content: ArtifactPointer {
            origin: HOST,
            digest: [7; 32],
            size: 48,
        },
    }
}

fn send(body: impl Into<String>) -> ProcSendRequest {
    ProcSendRequest {
        target: ProcTarget::Exact(PROC),
        body: body.into(),
        artifacts: Vec::new(),
        steer: false,
    }
}

fn spawn() -> ProcSpawnRequest {
    serde_json::from_value(json!({ "brief": { "text": "Review the proposed change." } })).unwrap()
}

fn tree_node(instance: ProcInstance, spawned_by: Option<ProcId>, state: ProcState) -> ProcTreeNode {
    ProcTreeNode {
        instance,
        spawned_by,
        host: HOST,
        display_ref: if spawned_by.is_some() { "p2" } else { "p1" }.into(),
        name: None,
        kind: ProcKind::Agent,
        state,
    }
}

fn waiting() -> ProcState {
    ProcState::Waiting {
        pending_children: BTreeSet::from([CHILD.proc_id]),
    }
}

fn envelope(seq: u64) -> MailboxEnvelope {
    MailboxEnvelope {
        seq,
        to: PROC.proc_id,
        from: EnvelopeSender::Proc(CHILD),
        kind: EnvelopeKind::Message,
        correlation: None,
        body: "Review is ready.".into(),
        artifacts: vec![artifact(SESSION)],
        created_ms: 21,
        consumed_ms: None,
    }
}

fn worktree() -> WorktreeDelivery {
    WorktreeDelivery {
        branch: "octoii/wt/38-2".into(),
        worktree_path: PathBuf::from("/profile/worktrees/review"),
        base_commit: "a".repeat(40),
        head_commit: "b".repeat(40),
        diff_stat: "README.md | 1 +\n".into(),
        patch_artifact: Some(artifact(SESSION)),
    }
}

fn round_trip<T: Serialize + DeserializeOwned + Eq + std::fmt::Debug>(value: &T) {
    let frame = crate::framing::encode_frame(value).unwrap();
    assert_eq!(crate::framing::decode_frame::<T>(&frame).unwrap(), *value);
    let json = serde_json::to_string(value).unwrap();
    assert_eq!(serde_json::from_str::<T>(&json).unwrap(), *value);
}

#[test]
fn spawn_defaults_to_fresh_with_explicit_brief_and_scope() {
    let mut request = spawn();
    assert_eq!(request.context, ContextMode::Fresh);
    assert_eq!(request.isolation, ProcIsolation::Shared);
    assert_eq!(request.validate_for_session(SESSION), Ok(()));
    round_trip(&request);

    request.brief.artifacts.push(artifact(OTHER_SESSION));
    assert_eq!(
        request.validate_for_session(SESSION),
        Err(OrchestrationError::ArtifactScope)
    );
    assert_eq!(request.validate_for_session(OTHER_SESSION), Ok(()));
    request.brief.text = "相".repeat(MAX_BRIEF_BYTES / 3 + 1);
    assert_eq!(request.validate(), Err(OrchestrationError::Brief));
    request.brief.text = " ".into();
    assert_eq!(request.validate(), Err(OrchestrationError::Brief));
}

#[test]
fn spawn_checks_names_budget_references_and_embedded_driver_text() {
    let mut request = spawn();
    request.profile = Some("../agent".into());
    assert_eq!(request.validate(), Err(OrchestrationError::Profile));
    request.profile = Some("review_agent".into());
    request.model = Some("provider/".into());
    assert_eq!(request.validate(), Err(OrchestrationError::Model));
    request.model = Some("provider/vendor/model".into());
    request.driver = Some(DriverKind::Acp {
        extension_id: "bad\nargument".into(),
    });
    assert_eq!(request.validate(), Err(OrchestrationError::Driver));
    request.driver = Some(DriverKind::Acp {
        extension_id: "review".into(),
    });
    request.isolation = ProcIsolation::Worktree {
        base_ref: Some("--flag".into()),
    };
    assert_eq!(request.validate(), Err(OrchestrationError::Isolation));
    request.isolation = ProcIsolation::Worktree {
        base_ref: Some("refs/heads/main".into()),
    };
    request.context = ContextMode::Fork {
        from: ProcRef::local("bad/target"),
        at_seq: Some(24),
    };
    assert_eq!(request.validate(), Err(OrchestrationError::Target));
    request.context = ContextMode::Fork {
        from: ProcRef::local("p7"),
        at_seq: Some(24),
    };
    request.budget = Some(ProcBudget {
        max_depth: ProcBudget::DEPTH_LIMIT + 1,
        ..Default::default()
    });
    assert_eq!(request.validate(), Err(OrchestrationError::Budget));
    request.budget = Some(ProcBudget {
        max_depth: ProcBudget::DEPTH_LIMIT,
        ..Default::default()
    });
    request.name = Some("p42".into());
    assert_eq!(request.validate(), Err(OrchestrationError::Name));
    request.name = Some("reviewer".into());
    assert_eq!(request.validate(), Ok(()));
    round_trip(&request);
}

#[test]
fn send_keeps_overflow_for_externalization_and_reserves_its_attachment() {
    let mut request = send(format!("{}🧪after", "a".repeat(MAX_MAILBOX_BODY_BYTES - 2)));
    let original = request.body.clone();
    request.artifacts = vec![artifact(SESSION); MAX_MAILBOX_ARTIFACTS - 1];
    assert_eq!(request.validate_for_session(SESSION), Ok(()));
    assert_eq!(request.body, original);
    round_trip(&request);

    let mut inline = request.body.clone();
    truncate_mailbox_body(&mut inline);
    assert_eq!(inline.len(), MAX_MAILBOX_BODY_BYTES - 2);
    assert!(original.ends_with("🧪after"));
    request.artifacts.push(artifact(SESSION));
    assert_eq!(request.validate(), Err(OrchestrationError::Artifacts));

    request.body = "x".repeat(MAX_MAILBOX_BODY_BYTES);
    assert_eq!(request.validate_for_session(SESSION), Ok(()));
    assert_eq!(
        request.validate_for_session(OTHER_SESSION),
        Err(OrchestrationError::ArtifactScope)
    );
    request.artifacts[0].content.size = 0;
    assert_eq!(request.validate(), Err(OrchestrationError::Artifacts));

    request.artifacts.clear();
    request.body = "x".repeat(MAX_SEND_BODY_BYTES);
    assert_eq!(request.validate(), Ok(()));
    request.body.push('x');
    assert_eq!(request.validate(), Err(OrchestrationError::Body));
    request.body = "x\0y".into();
    assert_eq!(request.validate(), Err(OrchestrationError::Body));
    request.body.clear();
    assert_eq!(request.validate(), Err(OrchestrationError::Body));
    request.artifacts.push(artifact(SESSION));
    assert_eq!(request.validate_for_session(SESSION), Ok(()));
}

#[test]
fn json_requests_reject_unknown_fields_and_forged_envelope_metadata() {
    let canonical = serde_json::to_value(send("result")).unwrap();
    for key in [
        "sender",
        "from",
        "kind",
        "session",
        "seq",
        "correlation",
        "created_ms",
        "consumed_ms",
        "wake",
    ] {
        let mut changed = canonical.clone();
        changed[key] = Value::Null;
        assert!(
            serde_json::from_value::<ProcSendRequest>(changed).is_err(),
            "{key}"
        );
    }
    let mut typed = send("result");
    typed.artifacts = vec![artifact(SESSION)];
    for path in ["/target/Exact", "/artifacts/0", "/artifacts/0/content"] {
        let mut changed = serde_json::to_value(&typed).unwrap();
        changed.pointer_mut(path).unwrap()["unknown"] = json!(1);
        assert!(
            serde_json::from_value::<ProcSendRequest>(changed).is_err(),
            "{path}"
        );
    }
    let mut changed = canonical;
    changed["target"] = json!({ "Ref": {"handle": "p1", "gen": 7 } });
    assert!(serde_json::from_value::<ProcSendRequest>(changed).is_err());

    for changed in [
        json!({ "brief": "short string" }),
        json!({ "spec": {}, "brief": {"text": "Task"} }),
        json!({ "brief": {"text": "Task", "from": "caller"} }),
        json!({ "brief": {"text": "Task"}, "driver": {"Pty": {"agent": "test", "command": "bad"}} }),
        json!({ "brief": {"text": "Task"}, "isolation": {"worktree": {"base_ref": "HEAD", "root": "/tmp"}} }),
        json!({ "brief": {"text": "Task"}, "context": {"Fork": {"from": {"handle": "p1"}, "history": "all"}} }),
        json!({ "brief": {"text": "Task"}, "budget": {"max_depth": 1, "burst": 2} }),
    ] {
        assert!(
            serde_json::from_value::<ProcSpawnRequest>(changed.clone()).is_err(),
            "{changed}"
        );
    }

    assert!(
        serde_json::from_value::<ProcReadRequest>(json!({
            "target": {"Ref": {"handle": "p1"}},
            "tail_lines": 0,
            "ack": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ProcStopRequest>(json!({
            "target": {"Ref": {"handle": "p1"}},
            "force": true
        }))
        .is_err()
    );
}

#[test]
fn request_enums_keep_their_core_postcard_representation() {
    let reference = ProcRef {
        host: Some(ProcHost::Name("test-host".into())),
        handle: "review".into(),
    };
    let contexts = [
        ContextMode::Fresh,
        ContextMode::Resume {
            from: reference.clone(),
        },
        ContextMode::Fork {
            from: reference.clone(),
            at_seq: None,
        },
        ContextMode::Fork {
            from: reference.clone(),
            at_seq: Some(49),
        },
        ContextMode::Handoff {
            from: reference.clone(),
            include_artifacts: true,
        },
    ];
    let drivers = [
        None,
        Some(DriverKind::Pty { agent: None }),
        Some(DriverKind::Pty {
            agent: Some("review".into()),
        }),
        Some(DriverKind::Acp {
            extension_id: "acp-agent".into(),
        }),
        Some(DriverKind::Direct {
            provider: DirectProvider::Codex,
        }),
        Some(DriverKind::Direct {
            provider: DirectProvider::Claude,
        }),
        Some(DriverKind::Builtin),
        Some(DriverKind::RemoteCommand),
        Some(DriverKind::RemoteTerminal),
    ];
    for (index, driver) in drivers.into_iter().enumerate() {
        let mut request = spawn();
        request.context = contexts[index % contexts.len()].clone();
        request.driver = driver;
        request.isolation = if index % 2 == 0 {
            ProcIsolation::Shared
        } else {
            ProcIsolation::Worktree {
                base_ref: Some("HEAD".into()),
            }
        };
        assert_eq!(request.validate(), Ok(()));
        round_trip(&request);
    }
    let mut request = send("x");
    request.target = ProcTarget::Ref(reference.clone());
    round_trip(&request);
    let request = ProcStopRequest {
        target: ProcTarget::Exact(PROC),
        cascade: true,
        reason: None,
    };
    let mut expected = vec![1]; // ProcTarget::Exact
    expected.extend_from_slice(&PROC.proc_id.0);
    expected.extend_from_slice(&[7, 1, 0]); // exact generation, cascade, reason
    assert_eq!(postcard::to_stdvec(&request).unwrap(), expected);
    round_trip(&request);
    let bad_target = ProcTarget::Exact(ProcInstance {
        instance_gen: 0,
        ..PROC
    });
    assert_eq!(
        ProcReadRequest {
            target: bad_target.clone(),
            include_mailbox: false,
            tail_lines: None
        }
        .validate(),
        Err(OrchestrationError::Target)
    );
    assert_eq!(
        ProcStopRequest {
            target: bad_target,
            ..request
        }
        .validate(),
        Err(OrchestrationError::Target)
    );
}

#[test]
fn projections_pin_waiting_state_tree_and_ordered_mailbox() {
    let root = tree_node(PROC, None, waiting());
    let child = tree_node(CHILD, Some(PROC.proc_id), ProcState::Idle);
    let mut tree = ProcTreeSnapshot {
        session: SESSION,
        nodes: vec![root.clone(), child],
        has_more: false,
    };
    assert_eq!(tree.validate(), Ok(()));
    round_trip(&tree);
    tree.nodes[0].spawned_by = Some(CHILD.proc_id);
    assert_eq!(tree.validate(), Err(OrchestrationError::Tree));
    tree.nodes.remove(0);
    assert_eq!(tree.validate(), Ok(()));
    tree.nodes.push(tree.nodes[0].clone());
    assert_eq!(tree.validate(), Err(OrchestrationError::Tree));

    let mut mailbox = MailboxSnapshot {
        owner: PROC,
        envelopes: vec![envelope(2), envelope(8)],
        has_more: true,
    };
    assert_eq!(mailbox.validate_for_session(SESSION), Ok(()));
    round_trip(&mailbox);
    assert_eq!(
        mailbox.validate_for_session(OTHER_SESSION),
        Err(OrchestrationError::MailboxEnvelope(
            MailboxError::ArtifactScope
        )),
    );
    mailbox.envelopes.swap(0, 1);
    assert_eq!(
        mailbox.validate_for_session(SESSION),
        Err(OrchestrationError::Mailbox)
    );
    mailbox.envelopes.remove(1);
    mailbox.envelopes[0].to = CHILD.proc_id;
    assert_eq!(
        mailbox.validate_for_session(SESSION),
        Err(OrchestrationError::Mailbox)
    );
    mailbox.envelopes = (1..=MAX_MAILBOX_VIEW_ENTRIES as u64 + 1)
        .map(envelope)
        .collect();
    assert_eq!(
        mailbox.validate_for_session(SESSION),
        Err(OrchestrationError::Mailbox)
    );

    let mut invalid = root;
    invalid.kind = ProcKind::Command;
    assert_eq!(invalid.validate(), Err(OrchestrationError::Tree));
}

#[test]
fn read_and_stop_bound_text_and_preserve_large_cascade_totals() {
    let mut request = ProcReadRequest {
        target: ProcTarget::Exact(CHILD),
        include_mailbox: true,
        tail_lines: Some(MAX_PROC_TAIL_LINES),
    };
    assert_eq!(request.validate(), Ok(()));
    round_trip(&request);
    request.tail_lines = Some(MAX_PROC_TAIL_LINES + 1);
    assert_eq!(request.validate(), Err(OrchestrationError::Tail));

    let mut reply = ProcReadReply {
        session: SESSION,
        process: tree_node(
            CHILD,
            Some(PROC.proc_id),
            ProcState::Exited { code: Some(0) },
        ),
        summary: Some("Finished.".into()),
        tail: vec!["one line".into()],
        artifacts: vec![artifact(SESSION)],
        mailbox: Some(MailboxSnapshot {
            owner: CHILD,
            envelopes: Vec::new(),
            has_more: false,
        }),
        worktree: Some(worktree()),
    };
    assert_eq!(reply.validate(), Ok(()));
    round_trip(&reply);
    reply.worktree.as_mut().unwrap().patch_artifact = Some(artifact(OTHER_SESSION));
    assert_eq!(reply.validate(), Err(OrchestrationError::ArtifactScope));
    reply.worktree = None;
    reply.mailbox.as_mut().unwrap().owner = PROC;
    assert_eq!(reply.validate(), Err(OrchestrationError::Mailbox));
    reply.mailbox = None;
    reply.tail = vec!["x".repeat(MAX_PROC_TAIL_BYTES + 1)];
    assert_eq!(reply.validate(), Err(OrchestrationError::Tail));
    reply.tail = vec!["one\nextra".into()];
    assert_eq!(reply.validate(), Err(OrchestrationError::Tail));

    let receipt = ProcSpawnReply {
        instance: CHILD,
        display_ref: "p2".into(),
        worktree_branch: Some(worktree().branch),
    };
    assert_eq!(receipt.validate(), Ok(()));
    round_trip(&receipt);
    let receipt = ProcSendReply {
        target: PROC,
        seq: 7,
        steered: true,
    };
    assert_eq!(receipt.validate(), Ok(()));
    round_trip(&receipt);

    let mut stop = ProcStopReply {
        total_stopped: 10_000,
        stopped: (0..MAX_STOP_RECEIPT_PROCS)
            .map(|id| ProcInstance {
                proc_id: ProcId((id as u128).to_be_bytes()),
                instance_gen: 1,
            })
            .collect(),
    };
    assert_eq!(stop.validate(), Ok(()));
    round_trip(&stop);
    stop.total_stopped = 1;
    assert_eq!(stop.validate(), Err(OrchestrationError::Receipt));
    stop.total_stopped = 0;
    stop.stopped.clear();
    assert_eq!(stop.validate(), Ok(()));
    round_trip(&stop);
    let stop = ProcStopRequest {
        target: ProcTarget::Exact(PROC),
        cascade: true,
        reason: Some("x".repeat(MAX_PROC_REASON_BYTES + 1)),
    };
    assert_eq!(stop.validate(), Err(OrchestrationError::Reason));

    let state = ProcState::Blocked {
        reason: BlockReason::Approval {
            approval_id: "ticket-1".into(),
        },
        summary: "Review required.".into(),
    };
    let node = tree_node(CHILD, Some(PROC.proc_id), state);
    assert_eq!(node.validate(), Ok(()));
    round_trip(&node);
    let mut changed = serde_json::to_value(&node).unwrap();
    changed["state"]["Blocked"]["reason"]["Approval"]["forged"] = json!(true);
    assert!(serde_json::from_value::<ProcTreeNode>(changed).is_err());
}

#[test]
fn projections_round_trip_all_lifecycle_variants() {
    for state in [
        ProcState::Starting,
        ProcState::Running,
        ProcState::Blocked {
            reason: BlockReason::Terminal,
            summary: "Waiting for terminal input.".into(),
        },
        ProcState::NeedsHandoff {
            reason: "Human handoff".into(),
        },
        ProcState::Idle,
        ProcState::Exited { code: Some(0) },
        ProcState::Failed {
            reason: "Driver failed".into(),
        },
        ProcState::Lost,
        ProcState::Unknown,
        waiting(),
    ] {
        let node = tree_node(PROC, None, state);
        assert_eq!(node.validate(), Ok(()));
        round_trip(&node);
    }

    let mut mailbox = MailboxSnapshot {
        owner: PROC,
        envelopes: vec![
            MailboxEnvelope {
                from: EnvelopeSender::Human,
                ..envelope(1)
            },
            envelope(2),
        ],
        has_more: false,
    };
    for (index, event) in [
        SystemEvent::ChildExited {
            child: CHILD,
            code: Some(0),
            delivery: Some(Box::new(worktree())),
        },
        SystemEvent::ChildFailed {
            child: CHILD,
            reason: "Driver failed".into(),
        },
        SystemEvent::ChildBlocked {
            child: CHILD,
            reason: BlockReason::Terminal,
        },
        SystemEvent::ChildInterrupted { child: CHILD },
        SystemEvent::Wakeup {
            source: "schedule:review".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        mailbox.envelopes.push(MailboxEnvelope {
            from: EnvelopeSender::System,
            kind: EnvelopeKind::System { event },
            ..envelope(index as u64 + 3)
        });
    }
    assert_eq!(mailbox.validate_for_session(SESSION), Ok(()));
    round_trip(&mailbox);
}

#[test]
fn waiting_child_set_is_independent_of_the_visible_tree_page() {
    let pending_children = (0..=MAX_PROC_TREE_NODES)
        .map(|number| ProcId((number as u128).to_be_bytes()))
        .collect();
    let snapshot = ProcTreeSnapshot {
        session: SESSION,
        nodes: vec![tree_node(
            PROC,
            None,
            ProcState::Waiting { pending_children },
        )],
        has_more: true,
    };
    assert_eq!(snapshot.validate(), Ok(()));
    round_trip(&snapshot);
}
