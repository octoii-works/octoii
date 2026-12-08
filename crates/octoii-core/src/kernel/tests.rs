mod orchestration;

use std::path::PathBuf;

use super::*;
use crate::{AccessMode, Capability, ProcClaims, ProcToken, SkillPrompt, WorkspaceIdentity};

thread_local! {
    pub(super) static VERIFIED_PROC_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const HOST: HostId = HostId([1; 32]);
const WORKSPACE: WorkspaceId = WorkspaceId([2; 16]);
const HOME: SessionId = SessionId([3; 16]);
const OTHER: SessionId = SessionId([4; 16]);
const NOW: u64 = 100;

fn session(id: SessionId) -> SessionRecord {
    SessionRecord {
        id,
        workspace: WORKSPACE,
        title: "Review".into(),
        created_ms: NOW,
    }
}

fn fixture() -> (Kernel, CallerPrincipal) {
    let mut kernel = Kernel::new(HOST);
    let human = CallerPrincipal::human_root();
    let root = if cfg!(windows) {
        "C:\\workspace"
    } else {
        "/workspace"
    };
    kernel
        .mutate(|tx| {
            tx.register_workspace(
                &human,
                WorkspaceRegistration {
                    id: WORKSPACE,
                    root: PathBuf::from(root),
                    generation: 1,
                    identity: WorkspaceIdentity {
                        device: 1,
                        inode: 5,
                    },
                },
            )
        })
        .unwrap();
    for id in [HOME, OTHER] {
        kernel
            .mutate(|tx| tx.create_session(&human, session(id), NOW))
            .unwrap();
    }
    (kernel, human)
}

#[test]
fn qualified_procs_resolve_by_host_without_sharing_local_labels() {
    let (mut kernel, human) = fixture();
    let local = spawn(&mut kernel, &human, 23, ProcKind::Command, AccessMode::Full);
    let remote = spawn(&mut kernel, &human, 24, ProcKind::Command, AccessMode::Full);
    let remote_host = HostId([9; 32]);
    let mut snapshot = kernel.snapshot();
    let record = snapshot
        .processes
        .iter_mut()
        .find(|row| row.instance() == remote)
        .unwrap();
    record.host = remote_host;
    record.display_ref = "p1".into();
    let restored = Kernel::rehydrate(snapshot.clone()).unwrap();
    assert_eq!(
        restored.resolve(&ProcRef::local("p1")).unwrap().instance(),
        local
    );
    let named: ProcRef = "vps/p1".parse().unwrap();
    assert_eq!(named.host, Some(ProcHost::Name("vps".into())));
    assert_eq!(
        restored
            .resolve_at(remote_host, &named.handle)
            .unwrap()
            .instance(),
        remote
    );
    let qualified: ProcRef = format!("{remote_host}/p1").parse().unwrap();
    assert_eq!(restored.resolve(&qualified).unwrap().instance(), remote);
    assert!(matches!(
        restored.resolve(&ProcRef::local(remote.proc_id.to_string())),
        Err(GateError::UnknownProc)
    ));
    snapshot
        .processes
        .iter_mut()
        .find(|row| row.instance() == remote)
        .unwrap()
        .host = HOST;
    assert!(Kernel::rehydrate(snapshot).is_err());
}

fn request(kind: ProcKind, mode: AccessMode) -> SpawnRequest {
    SpawnRequest {
        program: "fixture".into(),
        kind,
        access_mode: mode,
        ..SpawnRequest::default()
    }
}

fn spawn(
    kernel: &mut Kernel,
    caller: &CallerPrincipal,
    id: u8,
    kind: ProcKind,
    mode: AccessMode,
) -> ProcInstance {
    let admission = DriverAdmission::native_pty();
    let spec = kernel
        .mutate(|tx| {
            tx.begin_spawn(
                caller,
                HOME,
                request(kind, mode),
                admission,
                ProcId([id; 16]),
                NOW,
            )
        })
        .unwrap();
    kernel
        .mutate(|tx| tx.complete_start(spec.instance, admission, NOW))
        .unwrap();
    spec.instance
}

fn principal(
    kernel: &Kernel,
    instance: ProcInstance,
    added: impl IntoIterator<Item = Capability>,
) -> CallerPrincipal {
    let record = kernel.proc(instance).unwrap();
    let mut claims = ProcClaims::pty(instance, record.session_id, NOW + 10);
    claims.attenuate(record, added);
    CallerPrincipal::from_proc_claims(claims)
}

#[test]
fn derived_identity_fails_all_executor_admission_paths() {
    let (mut kernel, human) = fixture();
    let root = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Auto);
    let root_caller = principal(&kernel, root, [Capability::Spawn]);
    let child = spawn(
        &mut kernel,
        &root_caller,
        11,
        ProcKind::Agent,
        AccessMode::Ask,
    );
    assert_eq!(kernel.proc(child).unwrap().spawned_by, Some(root.proc_id));
    let child_caller = principal(&kernel, child, [Capability::Spawn, Capability::Schedule]);
    assert!(
        !child_caller
            .proc_claims()
            .unwrap()
            .capabilities
            .contains(&Capability::Spawn)
    );
    let before = kernel.snapshot();
    for entry in [
        ExecutorEntrance::Spawn(HOME),
        ExecutorEntrance::Spawn(OTHER),
        ExecutorEntrance::CreateSession(WORKSPACE),
        ExecutorEntrance::Fork(HOME),
        ExecutorEntrance::Handoff(root),
        ExecutorEntrance::IndependentSchedule(HOME),
        ExecutorEntrance::IndependentSchedule(OTHER),
    ] {
        assert_eq!(
            kernel.authorize(&child_caller, Operation::CreateExecutor(entry), NOW),
            Err(GateError::DelegationDepth)
        );
    }
    assert!(matches!(
        kernel.mutate(|tx| tx.begin_fork(
            &child_caller,
            ForkDestination {
                source: HOME,
                session: session(SessionId([8; 16]))
            },
            request(ProcKind::Command, AccessMode::Ask),
            DriverAdmission::native_pty(),
            ProcId([12; 16]),
            NOW
        )),
        Err(GateError::DelegationDepth)
    ));
    assert_eq!(before, kernel.snapshot());
}

#[test]
fn native_agent_guarantees_are_verified_before_input_and_on_reconfiguration() {
    let (mut kernel, human) = fixture();
    let mut spawn = request(ProcKind::Agent, AccessMode::Ask);
    spawn.requirements.blocks_native_subagents = true;
    spawn.initial_input = Some("authorized task".into());
    spawn.skill_prompt = SkillPrompt::Disabled;
    let admission = DriverAdmission::native_pty();
    assert!(matches!(
        kernel.mutate(|tx| tx.begin_spawn(
            &human,
            HOME,
            spawn.clone(),
            admission,
            ProcId([10; 16]),
            NOW
        )),
        Err(GateError::NativeSubagentsUnverified)
    ));
    let mut verified = admission;
    verified.caps.blocks_native_subagents = true;
    let accepted = kernel
        .mutate(|tx| tx.begin_spawn(&human, HOME, spawn, verified, ProcId([10; 16]), NOW))
        .unwrap();
    assert_eq!(
        kernel.mutate(|tx| tx.complete_start(accepted.instance, admission, NOW)),
        Err(GateError::NativeSubagentsUnverified)
    );
    assert_eq!(
        kernel.authorize(&human, Operation::SendProc(accepted.instance), NOW),
        Err(GateError::InvalidTransition)
    );
    kernel
        .mutate(|tx| tx.complete_start(accepted.instance, verified, NOW))
        .unwrap();
    assert_eq!(
        kernel.mutate(|tx| tx.reverify_driver(&human, accepted.instance, admission, NOW)),
        Err(GateError::NativeSubagentsUnverified)
    );
    assert!(
        kernel
            .policy(accepted.instance)
            .unwrap()
            .verified_caps
            .unwrap()
            .blocks_native_subagents
    );
    kernel
        .mutate(|tx| tx.transition(accepted.instance, ProcState::Unknown, NOW))
        .unwrap();
    assert_eq!(
        kernel.mutate(|tx| tx.complete_start(accepted.instance, admission, NOW)),
        Err(GateError::NativeSubagentsUnverified)
    );
    assert_eq!(
        kernel.authorize(&human, Operation::SendProc(accepted.instance), NOW),
        Err(GateError::InvalidTransition)
    );
}

#[test]
fn credentials_are_expiring_scoped_and_ceiling_checked() {
    let (mut kernel, human) = fixture();
    let agent = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Ask);
    let privileged = spawn(&mut kernel, &human, 11, ProcKind::Command, AccessMode::Full);
    let token = ProcToken::from_bytes([0xba; 32]);
    assert!(format!("{token:?}").contains("[redacted]"));
    let default = principal(&kernel, agent, []);
    assert_eq!(
        kernel.authorize(&default, Operation::ReadSession(HOME), NOW),
        Ok(())
    );
    assert_eq!(
        kernel.authorize(&default, Operation::ReadSession(OTHER), NOW),
        Err(GateError::Unauthorized)
    );
    assert_eq!(
        kernel.authorize(&default, Operation::CaptureTerminal(HOME, agent), NOW),
        Err(GateError::Unauthorized)
    );
    assert_eq!(
        kernel.authorize(&default, Operation::ReadSession(HOME), NOW + 10),
        Err(GateError::Expired)
    );
    let input_caller = principal(
        &kernel,
        agent,
        [Capability::SendInput, Capability::ControlTerminal],
    );
    assert_eq!(
        kernel.authorize(&input_caller, Operation::SendProc(privileged), NOW),
        Err(GateError::Unauthorized)
    );
    assert_eq!(
        kernel.authorize(&input_caller, Operation::ControlProc(privileged), NOW),
        Err(GateError::AccessEscalation)
    );
    let stale = ProcInstance {
        proc_id: agent.proc_id,
        instance_gen: agent.instance_gen + 1,
    };
    let stale_caller = CallerPrincipal::from_proc_claims(ProcClaims::pty(stale, HOME, NOW + 10));
    assert_eq!(
        kernel.authorize(&stale_caller, Operation::ReadSession(HOME), NOW),
        Err(GateError::Unauthorized)
    );
    let command = CallerPrincipal::from_proc_claims(ProcClaims::pty(privileged, HOME, NOW + 10));
    assert_eq!(
        kernel.authorize(&command, Operation::ReadSession(HOME), NOW),
        Err(GateError::Unauthorized)
    );
}

#[test]
fn cascade_fences_future_spawn_and_includes_commands() {
    let (mut kernel, human) = fixture();
    let parent = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Auto);
    let caller = principal(&kernel, parent, [Capability::Spawn]);
    let agent = spawn(&mut kernel, &caller, 11, ProcKind::Agent, AccessMode::Auto);
    let command = spawn(&mut kernel, &caller, 12, ProcKind::Command, AccessMode::Ask);
    assert_eq!(
        kernel
            .mutate(|tx| tx.begin_stop(&human, parent, Cascade::All, NOW))
            .unwrap(),
        [parent, agent, command]
    );
    assert_eq!(
        kernel.authorize(
            &caller,
            Operation::CreateExecutor(ExecutorEntrance::Spawn(HOME)),
            NOW
        ),
        Err(GateError::Stopping)
    );
    assert!(kernel.is_stopping(agent));
    assert!(kernel.is_stopping(command));
    let serialized = serde_json::to_vec(&kernel.snapshot()).unwrap();
    let persisted = serde_json::from_slice(&serialized).unwrap();
    let mut restored = Kernel::rehydrate(persisted).unwrap();
    assert_eq!(restored.snapshot(), kernel.snapshot());
    restored
        .mutate(|tx| tx.transition(parent, ProcState::Exited { code: Some(0) }, NOW + 1))
        .unwrap();
    assert!(restored.proc(command).unwrap().state.accepts_input());
    assert!(!restored.is_stopping(parent));
    assert!(matches!(
        restored.mutate(|tx| tx.transition(
            ProcInstance {
                proc_id: agent.proc_id,
                instance_gen: 2
            },
            ProcState::Lost,
            NOW + 1
        )),
        Err(GateError::StaleInstance)
    ));
}

#[test]
fn snapshot_verifier_rejects_forged_lineage_or_admission() {
    let (mut kernel, human) = fixture();
    let parent = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Auto);
    let caller = principal(&kernel, parent, [Capability::Spawn]);
    spawn(&mut kernel, &caller, 11, ProcKind::Agent, AccessMode::Ask);
    let mut bad = kernel.snapshot();
    bad.processes[0].spawned_by = Some(bad.processes[1].id);
    assert!(matches!(
        Kernel::rehydrate(bad),
        Err(GateError::InvalidSnapshot(_))
    ));
    let mut bad = kernel.snapshot();
    bad.policies[1].requirements.precise_native_subagent_budget = true;
    assert!(matches!(
        Kernel::rehydrate(bad),
        Err(GateError::InvalidSnapshot(_))
    ));
}

fn spawn_spec(
    kernel: &mut Kernel,
    caller: &CallerPrincipal,
    session: SessionId,
    request: SpawnRequest,
    id: u8,
) -> Result<ProcInstance, GateError> {
    let admission = DriverAdmission::native_pty();
    let spec = kernel
        .mutate(|tx| tx.begin_spawn(caller, session, request, admission, ProcId([id; 16]), NOW))?;
    kernel.mutate(|tx| tx.complete_start(spec.instance, admission, NOW))?;
    Ok(spec.instance)
}

fn durable_principal(kernel: &Kernel, instance: ProcInstance) -> CallerPrincipal {
    CallerPrincipal::from_proc_claims(kernel.proc_claims(instance, NOW + 10).unwrap())
}

#[test]
fn named_procs_are_unique_in_a_session_and_ambiguous_without_scope() {
    let (mut kernel, human) = fixture();
    let named = SpawnRequest {
        name: Some("reviewer_2".into()),
        ..request(ProcKind::Agent, AccessMode::Auto)
    };
    let first = spawn_spec(&mut kernel, &human, HOME, named.clone(), 10).unwrap();
    assert_eq!(
        spawn_spec(&mut kernel, &human, HOME, named.clone(), 11),
        Err(GateError::AlreadyExists)
    );
    let other = spawn_spec(&mut kernel, &human, OTHER, named, 11).unwrap();
    assert!(matches!(
        kernel.resolve(&ProcRef::local("reviewer_2")),
        Err(GateError::AmbiguousProc)
    ));
    for (session, expected) in [(HOME, first), (OTHER, other)] {
        assert_eq!(
            kernel
                .resolve_at_in_session(HOST, "reviewer_2", Some(session))
                .unwrap()
                .instance(),
            expected
        );
    }
    assert!(matches!(
        kernel.resolve_at_in_session(HOST, &first.proc_id.to_string(), Some(OTHER)),
        Err(GateError::UnknownProc)
    ));
    for name in ["", "Reviewer", "1review", "p17", "a/b", "a β"] {
        let malformed = SpawnRequest {
            name: Some(name.into()),
            ..request(ProcKind::Agent, AccessMode::Auto)
        };
        assert_eq!(
            spawn_spec(&mut kernel, &human, HOME, malformed, 12),
            Err(GateError::InvalidProcRef),
        );
    }
    let isolation = ProcIsolation::Worktree {
        base_ref: Some("review-base".into()),
    };
    let isolated = spawn_spec(
        &mut kernel,
        &human,
        HOME,
        SpawnRequest {
            isolation: isolation.clone(),
            ..request(ProcKind::Command, AccessMode::Auto)
        },
        12,
    )
    .unwrap();
    assert_eq!(kernel.proc(isolated).unwrap().isolation, isolation);
}

#[test]
fn sibling_spawns_share_durable_ancestor_quota() {
    let (mut kernel, human) = fixture();
    let parent = spawn_spec(
        &mut kernel,
        &human,
        HOME,
        SpawnRequest {
            budget: Some(ProcBudget {
                max_concurrent_children: 2,
                max_depth: 2,
                max_total_spawns: 3,
                idle_ttl_secs: Some(90),
                ..ProcBudget::default()
            }),
            granted_caps: [
                Capability::Spawn,
                Capability::SendInput,
                Capability::KillProcess,
            ]
            .into(),
            ..request(ProcKind::Agent, AccessMode::Auto)
        },
        10,
    )
    .unwrap();
    let parent_caller = durable_principal(&kernel, parent);
    let child_request = SpawnRequest {
        budget: Some(ProcBudget {
            max_depth: 3,
            idle_ttl_secs: Some(120),
            ..ProcBudget::default()
        }),
        ..request(ProcKind::Agent, AccessMode::Ask)
    };
    let first = spawn_spec(&mut kernel, &parent_caller, HOME, child_request.clone(), 11).unwrap();
    assert!(matches!(
        kernel.check_concurrent_children(parent, 1, None),
        Err(GateError::ChildQuotaExceeded {
            active: 1,
            limit: 1,
            ..
        })
    ));
    assert_eq!(
        kernel.check_concurrent_children(parent, 1, Some(first.proc_id)),
        Ok(())
    );
    let second = spawn_spec(&mut kernel, &parent_caller, HOME, child_request.clone(), 12).unwrap();
    assert_eq!(
        kernel.proc(first).unwrap().budget,
        ProcBudget {
            max_concurrent_children: 2,
            max_depth: 1,
            max_total_spawns: 2,
            idle_ttl_secs: Some(90),
            ..ProcBudget::default()
        }
    );
    kernel
        .mutate(|tx| tx.transition(second, ProcState::Idle, NOW))
        .unwrap();
    assert_eq!(
        spawn_spec(&mut kernel, &parent_caller, HOME, child_request.clone(), 13),
        Err(GateError::ChildQuotaExceeded {
            active: 2,
            limit: 2,
            reusable_idle: vec![ProcRef::local("p3")],
        })
    );
    let first_caller = durable_principal(&kernel, first);
    let leaf = spawn_spec(&mut kernel, &first_caller, HOME, child_request.clone(), 13).unwrap();
    assert!(matches!(
        kernel.check_concurrent_children(parent, 2, Some(leaf.proc_id)),
        Err(GateError::ChildQuotaExceeded {
            active: 2,
            limit: 2,
            ..
        })
    ));
    assert_eq!(kernel.proc(leaf).unwrap().depth(), 2);
    assert_eq!(kernel.proc(leaf).unwrap().budget.max_depth, 0);
    let leaf_caller = durable_principal(&kernel, leaf);
    assert_eq!(
        spawn_spec(&mut kernel, &leaf_caller, HOME, child_request.clone(), 14),
        Err(GateError::DelegationDepth)
    );
    kernel
        .mutate(|tx| tx.transition(leaf, ProcState::Exited { code: Some(0) }, NOW))
        .unwrap();
    let mut forged = kernel.snapshot();
    forged
        .processes
        .iter_mut()
        .find(|record| record.instance() == parent)
        .unwrap()
        .budget
        .max_total_spawns = 2;
    forged
        .processes
        .iter_mut()
        .find(|record| record.instance() == first)
        .unwrap()
        .budget
        .max_total_spawns = 1;
    assert!(Kernel::rehydrate(forged).is_err());
    let persisted = serde_json::to_vec(&kernel.snapshot()).unwrap();
    let mut restored = Kernel::rehydrate(serde_json::from_slice(&persisted).unwrap()).unwrap();
    let second_caller = durable_principal(&restored, second);
    assert_eq!(
        spawn_spec(&mut restored, &second_caller, HOME, child_request, 14),
        Err(GateError::ChildQuotaExceeded {
            active: 3,
            limit: 3,
            reusable_idle: vec![]
        })
    );
}

#[test]
fn agent_can_stop_only_owned_descendants_including_forked_sessions() {
    let (mut kernel, human) = fixture();
    let caps = [
        Capability::Spawn,
        Capability::SendInput,
        Capability::KillProcess,
    ];
    let root = spawn_spec(
        &mut kernel,
        &human,
        HOME,
        SpawnRequest {
            granted_caps: caps.into(),
            budget: Some(ProcBudget {
                max_depth: 3,
                ..ProcBudget::default()
            }),
            ..request(ProcKind::Agent, AccessMode::Auto)
        },
        10,
    )
    .unwrap();
    let root_caller = durable_principal(&kernel, root);
    let child = spawn_spec(
        &mut kernel,
        &root_caller,
        HOME,
        SpawnRequest {
            budget: Some(ProcBudget {
                max_depth: 2,
                ..ProcBudget::default()
            }),
            ..request(ProcKind::Agent, AccessMode::Auto)
        },
        11,
    )
    .unwrap();
    let child_caller = durable_principal(&kernel, child);
    let grandchild = spawn_spec(
        &mut kernel,
        &child_caller,
        HOME,
        request(ProcKind::Agent, AccessMode::Auto),
        12,
    )
    .unwrap();
    let grandchild_caller = durable_principal(&kernel, grandchild);
    let leaf = spawn_spec(
        &mut kernel,
        &grandchild_caller,
        HOME,
        request(ProcKind::Agent, AccessMode::Auto),
        15,
    )
    .unwrap();
    assert_eq!(kernel.proc(leaf).unwrap().depth(), ProcBudget::DEPTH_LIMIT);
    assert_eq!(kernel.proc(leaf).unwrap().budget.max_depth, 0);
    let admission = DriverAdmission::native_pty();
    let forked = kernel
        .mutate(|tx| {
            tx.begin_fork(
                &child_caller,
                ForkDestination {
                    source: HOME,
                    session: session(SessionId([8; 16])),
                },
                request(ProcKind::Command, AccessMode::Ask),
                admission,
                ProcId([13; 16]),
                NOW,
            )
        })
        .unwrap()
        .instance;
    kernel
        .mutate(|tx| tx.complete_start(forked, admission, NOW))
        .unwrap();
    let unrelated = spawn(
        &mut kernel,
        &human,
        14,
        ProcKind::Agent,
        AccessMode::ReadOnly,
    );
    assert_eq!(
        kernel.authorize(&root_caller, Operation::ReadProc(grandchild), NOW),
        Ok(())
    );
    for operation in [
        Operation::SendProc(grandchild),
        Operation::SendProc(unrelated),
        Operation::KillProc(unrelated),
        Operation::KillProc(root),
        Operation::ReadProc(forked),
    ] {
        assert_eq!(
            kernel.authorize(&root_caller, operation, NOW),
            Err(GateError::Unauthorized)
        );
    }
    assert_eq!(
        kernel
            .mutate(|tx| tx.begin_stop(&root_caller, child, Cascade::All, NOW))
            .unwrap(),
        [child, grandchild, forked, leaf]
    );
    assert!(kernel.is_stopping(forked));
    assert!(!kernel.is_stopping(unrelated));
}

#[test]
fn durable_prefix_retains_exact_rows_and_a_separate_session_publication() {
    let (mut kernel, human) = fixture();
    let first = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Full);
    let second = spawn_spec(
        &mut kernel,
        &human,
        OTHER,
        request(ProcKind::Command, AccessMode::Ask),
        11,
    )
    .unwrap();
    let third_session = session(SessionId([32; 16]));
    let before = kernel.snapshot();

    let mut transaction = kernel.transaction();
    transaction
        .create_session(&human, third_session.clone(), NOW)
        .unwrap();
    transaction
        .begin_stop(&human, first, Cascade::No, NOW)
        .unwrap();
    transaction
        .begin_stop(&human, second, Cascade::No, NOW)
        .unwrap();
    let third = transaction
        .begin_spawn(
            &human,
            third_session.id,
            request(ProcKind::Command, AccessMode::Ask),
            DriverAdmission::native_pty(),
            ProcId([12; 16]),
            NOW,
        )
        .unwrap();
    let delta = transaction.into_delta().unwrap();
    assert_eq!(kernel.snapshot(), before);
    assert_eq!(kernel.indices, Indices::rebuild(&kernel));
    assert_eq!(delta.procs().len(), 3);
    assert_eq!(delta.sessions().len(), 1);

    let mut committed = delta.clone();
    committed.retain_procs_in_sessions(|id| id == HOME);
    committed.retain_session_changes(|id| id == third_session.id);
    let allocated = committed.next_display().unwrap().1;
    kernel.apply_delta(committed).unwrap();
    assert_eq!(kernel.snapshot().next_display, allocated);
    assert_eq!(kernel.session(third_session.id), Some(&third_session));
    assert!(kernel.is_stopping(first));
    assert!(!kernel.is_stopping(second));
    assert!(kernel.proc(third.instance).is_err());

    let committed = kernel.snapshot();
    assert_eq!(kernel.apply_delta(delta), Err(GateError::StaleInstance));
    assert_eq!(kernel.snapshot(), committed);
    assert_eq!(kernel.indices, Indices::rebuild(&kernel));
    crate::verify::StateVerifier::kernel(&kernel).unwrap();
}

#[test]
fn cascade_delta_rollback_restores_indexed_cross_session_lineage() {
    let (mut kernel, human) = fixture();
    let parent = spawn_spec(
        &mut kernel,
        &human,
        HOME,
        SpawnRequest {
            granted_caps: [Capability::Spawn].into(),
            ..request(ProcKind::Agent, AccessMode::Auto)
        },
        10,
    )
    .unwrap();
    let caller = durable_principal(&kernel, parent);
    let before = kernel.snapshot();
    {
        let mut transaction = kernel.transaction();
        let fork = transaction
            .begin_fork(
                &caller,
                ForkDestination {
                    source: HOME,
                    session: session(SessionId([32; 16])),
                },
                request(ProcKind::Agent, AccessMode::Ask),
                DriverAdmission::native_pty(),
                ProcId([2; 16]),
                NOW,
            )
            .unwrap();
        let stopped = transaction
            .begin_stop(&human, parent, Cascade::All, NOW)
            .unwrap();
        assert_eq!(stopped, [parent, fork.instance]);
        assert_eq!(transaction.indices.spent.get(&parent.proc_id), Some(&1));
        // Let the transaction drop with both the child addition and stop fences staged.
    }
    assert_eq!(kernel.snapshot(), before);
    assert_eq!(kernel.indices, Indices::rebuild(&kernel));
}

#[test]
fn mutation_verifier_scales_with_touched_rows_in_a_thousand_proc_session() {
    const ITERATIONS: usize = 1_000;
    let run = |population: usize| {
        let (mut kernel, human) = fixture();
        for number in 0..population {
            let id = ProcId((number as u128).to_be_bytes());
            kernel
                .mutate(|tx| {
                    let proc = tx.begin_spawn(
                        &human,
                        HOME,
                        request(ProcKind::Command, AccessMode::Ask),
                        DriverAdmission::native_pty(),
                        id,
                        NOW,
                    )?;
                    tx.complete_start(proc.instance, DriverAdmission::native_pty(), NOW)
                })
                .unwrap();
        }
        let instance = kernel.resolve_at(HOST, "p1").unwrap().instance();
        VERIFIED_PROC_ROWS.set(0);
        for index in 0..ITERATIONS {
            let state = if index % 2 == 0 {
                ProcState::Idle
            } else {
                ProcState::Running
            };
            let mut transaction = kernel.transaction();
            transaction.transition(instance, state, NOW).unwrap();
            let delta = transaction.into_delta().unwrap();
            assert_eq!(delta.procs().len(), 1);
            assert_eq!(delta.sessions().len(), 0);
            kernel.apply_delta(delta).unwrap();
            assert_eq!(kernel.resolve_at(HOST, "p1").unwrap().instance(), instance);
        }
        let checked = VERIFIED_PROC_ROWS.get();
        assert_eq!(
            checked,
            2 * ITERATIONS,
            "one row before and after durable publication"
        );
        assert_eq!(kernel.indices, Indices::rebuild(&kernel));
        crate::verify::StateVerifier::kernel(&kernel).unwrap();
        checked
    };

    assert_eq!(run(1), run(1_000));
}

#[test]
fn staged_parent_access_change_revalidates_untouched_children() {
    let (mut kernel, human) = fixture();
    let parent = spawn_spec(
        &mut kernel,
        &human,
        HOME,
        SpawnRequest {
            driver: DriverKind::Builtin,
            granted_caps: [Capability::Spawn].into(),
            ..request(ProcKind::Agent, AccessMode::Auto)
        },
        10,
    )
    .unwrap();
    let caller = durable_principal(&kernel, parent);
    let child = spawn_spec(
        &mut kernel,
        &caller,
        HOME,
        request(ProcKind::Command, AccessMode::Ask),
        11,
    )
    .unwrap();
    kernel
        .mutate(|tx| tx.transition(parent, ProcState::Idle, NOW))
        .unwrap();
    let before = kernel.snapshot();
    let mut transaction = kernel.transaction();
    transaction
        .configure_builtin(&human, parent, WorkMode::Plan, AccessMode::ReadOnly, NOW)
        .unwrap();
    assert!(matches!(
        transaction.into_delta(),
        Err(GateError::InvalidSnapshot(reason)) if reason == "invalid process delegation"
    ));
    assert_eq!(kernel.snapshot(), before);
    assert_eq!(kernel.proc(child).unwrap().access_mode, AccessMode::Ask);
    assert_eq!(kernel.indices, Indices::rebuild(&kernel));
}

#[test]
fn stale_proc_before_image_leaves_other_staged_rows_unapplied() {
    let (mut kernel, human) = fixture();
    let first = spawn(&mut kernel, &human, 10, ProcKind::Command, AccessMode::Ask);
    let second = spawn(&mut kernel, &human, 11, ProcKind::Command, AccessMode::Ask);
    let mut transaction = kernel.transaction();
    transaction.transition(first, ProcState::Idle, NOW).unwrap();
    transaction
        .transition(second, ProcState::Idle, NOW)
        .unwrap();
    let delta = transaction.into_delta().unwrap();

    kernel
        .mutate(|tx| tx.set_cwd_hint(first, "/a newer worktree".into()))
        .unwrap();
    let current = kernel.snapshot();
    assert_eq!(kernel.apply_delta(delta), Err(GateError::StaleInstance));
    assert_eq!(kernel.snapshot(), current);
    assert_eq!(kernel.indices, Indices::rebuild(&kernel));
}
