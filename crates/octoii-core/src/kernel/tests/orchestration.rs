use super::*;

fn owner(kernel: &mut Kernel, human: &CallerPrincipal, peer_messaging: bool) -> ProcInstance {
    spawn_spec(
        kernel,
        human,
        HOME,
        SpawnRequest {
            granted_caps: [
                Capability::Spawn,
                Capability::SendInput,
                Capability::KillProcess,
            ]
            .into(),
            peer_messaging,
            budget: Some(ProcBudget {
                max_depth: 3,
                ..ProcBudget::default()
            }),
            ..request(ProcKind::Agent, AccessMode::Auto)
        },
        30,
    )
    .unwrap()
}

#[test]
fn mailbox_routes_preserve_raw_input_authority_and_require_peer_consent() {
    let (mut kernel, human) = fixture();
    let root = owner(&mut kernel, &human, true);
    let root_caller = durable_principal(&kernel, root);
    let child = |peer_messaging| SpawnRequest {
        peer_messaging,
        ..request(ProcKind::Agent, AccessMode::Ask)
    };
    let left = spawn_spec(&mut kernel, &root_caller, HOME, child(true), 31).unwrap();
    let right = spawn_spec(&mut kernel, &root_caller, HOME, child(true), 32).unwrap();
    let closed = spawn_spec(&mut kernel, &root_caller, HOME, child(false), 33).unwrap();
    let caller = durable_principal(&kernel, left);

    assert_eq!(
        Gate::assert_message_route(&kernel, &caller, root, NOW),
        Ok(())
    );
    assert_eq!(
        kernel.authorize(&caller, Operation::SendProc(root), NOW),
        Err(GateError::AccessEscalation)
    );
    assert_eq!(
        Gate::assert_message_route(&kernel, &root_caller, left, NOW),
        Ok(())
    );
    assert_eq!(
        Gate::assert_message_route(&kernel, &caller, right, NOW),
        Ok(())
    );
    assert_eq!(
        Gate::assert_message_route(&kernel, &caller, closed, NOW),
        Err(GateError::Unauthorized)
    );
    assert_eq!(
        Gate::assert_message_route(&kernel, &caller, left, NOW),
        Err(GateError::Unauthorized)
    );
    let closed_caller = durable_principal(&kernel, closed);
    assert_eq!(
        spawn_spec(&mut kernel, &closed_caller, HOME, child(true), 34),
        Err(GateError::Unauthorized),
    );
    let fork = kernel
        .mutate(|tx| {
            tx.begin_fork(
                &root_caller,
                crate::ForkDestination {
                    source: HOME,
                    session: session(SessionId([8; 16])),
                },
                child(true),
                DriverAdmission::native_pty(),
                ProcId([35; 16]),
                NOW,
            )
        })
        .unwrap()
        .instance;
    assert_eq!(
        Gate::assert_message_route(&kernel, &caller, fork, NOW),
        Err(GateError::Unauthorized)
    );
    assert_eq!(
        Gate::assert_message_route(&kernel, &root_caller, fork, NOW),
        Ok(())
    );
    assert_eq!(
        kernel.authorize(&root_caller, Operation::SendProc(fork), NOW),
        Err(GateError::Unauthorized)
    );
}

#[test]
fn cascade_rejects_an_operator_elevated_grandchild_before_staging_any_stop() {
    let (mut kernel, human) = fixture();
    let root = owner(&mut kernel, &human, false);
    let root_caller = durable_principal(&kernel, root);
    let middle = spawn_spec(
        &mut kernel,
        &root_caller,
        HOME,
        SpawnRequest {
            budget: Some(ProcBudget {
                max_depth: 2,
                ..ProcBudget::default()
            }),
            ..request(ProcKind::Agent, AccessMode::Ask)
        },
        31,
    )
    .unwrap();
    let caller = durable_principal(&kernel, middle);
    let ordinary = spawn_spec(
        &mut kernel,
        &caller,
        HOME,
        request(ProcKind::Command, AccessMode::Ask),
        32,
    )
    .unwrap();
    let elevated = spawn_spec(
        &mut kernel,
        &caller,
        HOME,
        SpawnRequest {
            driver: DriverKind::Builtin,
            ..request(ProcKind::Agent, AccessMode::Ask)
        },
        33,
    )
    .unwrap();
    kernel
        .mutate(|tx| tx.transition(elevated, ProcState::Idle, NOW))
        .unwrap();
    kernel
        .mutate(|tx| {
            tx.configure_builtin(&human, elevated, WorkMode::Execute, AccessMode::Full, NOW)
        })
        .unwrap();
    let mut kernel = Kernel::rehydrate(kernel.snapshot()).unwrap();
    let before = kernel.snapshot();
    assert_eq!(
        kernel.mutate(|tx| tx.begin_stop(&root_caller, middle, Cascade::All, NOW)),
        Err(GateError::Unauthorized),
    );
    assert_eq!(kernel.snapshot(), before);
    assert_eq!(
        kernel
            .mutate(|tx| tx.begin_stop(&human, middle, Cascade::All, NOW))
            .unwrap(),
        [middle, ordinary, elevated]
    );
}

#[test]
fn a_grandchild_charges_the_same_turn_and_cost_budget_as_its_sibling() {
    let (mut kernel, human) = fixture();
    let root = spawn_spec(
        &mut kernel,
        &human,
        HOME,
        SpawnRequest {
            granted_caps: [Capability::Spawn].into(),
            budget: Some(ProcBudget {
                max_turns: 2,
                max_cost_micros: Some(9),
                max_depth: 2,
                ..ProcBudget::default()
            }),
            ..request(ProcKind::Agent, AccessMode::Auto)
        },
        30,
    )
    .unwrap();
    let root_caller = durable_principal(&kernel, root);
    let middle = spawn_spec(
        &mut kernel,
        &root_caller,
        HOME,
        request(ProcKind::Agent, AccessMode::Auto),
        31,
    )
    .unwrap();
    let middle_caller = durable_principal(&kernel, middle);
    let leaf = spawn_spec(
        &mut kernel,
        &middle_caller,
        HOME,
        request(ProcKind::Agent, AccessMode::Auto),
        32,
    )
    .unwrap();
    assert_eq!(kernel.proc(leaf).unwrap().budget.max_depth, 0);
    assert!(
        !kernel
            .policy(leaf)
            .unwrap()
            .granted_caps
            .contains(&Capability::Spawn)
    );

    let sibling = spawn_spec(
        &mut kernel,
        &root_caller,
        HOME,
        request(ProcKind::Agent, AccessMode::Auto),
        33,
    )
    .unwrap();
    let head = kernel.snapshot();
    let delta = {
        let mut tx = kernel.transaction();
        tx.charge_turn(leaf, 4).unwrap();
        tx.into_delta().unwrap()
    };
    assert_eq!(kernel.snapshot(), head);
    kernel.apply_delta(delta).unwrap();
    assert_eq!(
        kernel.policy(root).unwrap().usage,
        ProcUsage {
            turns: 1,
            cost_micros: 4
        }
    );
    let newcomer = spawn_spec(
        &mut kernel,
        &root_caller,
        HOME,
        request(ProcKind::Agent, AccessMode::Auto),
        34,
    )
    .unwrap();
    assert_eq!(kernel.proc(newcomer).unwrap().budget.max_turns, 1);
    assert_eq!(
        kernel.proc(newcomer).unwrap().budget.max_cost_micros,
        Some(5)
    );
    let before = kernel.snapshot();
    assert_eq!(
        kernel.mutate(|tx| tx.charge_turn(sibling, 6)),
        Err(GateError::CostBudgetExceeded { spent: 4, limit: 9 }),
    );
    assert_eq!(kernel.snapshot(), before);
    kernel.mutate(|tx| tx.charge_turn(sibling, 5)).unwrap();
    assert_eq!(
        kernel.mutate(|tx| tx.charge_turn(middle, 0)),
        Err(GateError::TurnBudgetExceeded { used: 2, limit: 2 }),
    );
    let mut forged = kernel.snapshot();
    forged
        .policies
        .iter_mut()
        .find(|policy| policy.instance == root)
        .unwrap()
        .usage
        .turns = 1;
    assert!(matches!(
        Kernel::rehydrate(forged),
        Err(GateError::InvalidSnapshot(_))
    ));
}

#[test]
fn waiting_validates_direct_children_and_preserves_verified_admission() {
    let (mut kernel, human) = fixture();
    let root = owner(&mut kernel, &human, false);
    let caller = durable_principal(&kernel, root);
    let child = spawn_spec(
        &mut kernel,
        &caller,
        HOME,
        request(ProcKind::Command, AccessMode::Ask),
        31,
    )
    .unwrap();
    let foreign = spawn_spec(
        &mut kernel,
        &human,
        OTHER,
        request(ProcKind::Command, AccessMode::Ask),
        32,
    )
    .unwrap();
    assert_eq!(
        kernel.mutate(|tx| tx.park_waiting(root, [foreign.proc_id].into(), NOW)),
        Err(GateError::InvalidTransition),
    );
    let verified = kernel.policy(root).unwrap().verified_caps;
    kernel
        .mutate(|tx| tx.park_waiting(root, [child.proc_id].into(), NOW))
        .unwrap();
    assert!(
        matches!(&kernel.proc(root).unwrap().state, ProcState::Waiting { pending_children } if pending_children.contains(&child.proc_id))
    );
    assert_eq!(kernel.policy(root).unwrap().verified_caps, verified);
    kernel
        .mutate(|tx| tx.transition(child, ProcState::Exited { code: Some(0) }, NOW + 1))
        .unwrap();
    let mut kernel = Kernel::rehydrate(kernel.snapshot()).unwrap();
    kernel.mutate(|tx| tx.wake_waiting(root, NOW + 1)).unwrap();
    assert_eq!(kernel.proc(root).unwrap().state, ProcState::Idle);
    assert_eq!(kernel.policy(root).unwrap().verified_caps, verified);
}
