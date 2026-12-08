use std::{hint::black_box, path::PathBuf, time::Instant};

use octoii_core::{
    CallerPrincipal, DriverAdmission, HostId, Kernel, ProcId, ProcState, SessionId, SessionRecord,
    SpawnRequest, WorkspaceId, WorkspaceIdentity, WorkspaceRegistration,
};

fn main() {
    for population in [1, 1_000] {
        let host = HostId([1; 32]);
        let workspace = WorkspaceId([2; 16]);
        let session = SessionId([3; 16]);
        let human = CallerPrincipal::human_root();
        let mut kernel = Kernel::new(host);
        kernel
            .mutate(|tx| {
                tx.register_workspace(
                    &human,
                    WorkspaceRegistration {
                        id: workspace,
                        root: PathBuf::from("/benchmark"),
                        generation: 1,
                        identity: WorkspaceIdentity {
                            device: 1,
                            inode: 1,
                        },
                    },
                )?;
                tx.create_session(
                    &human,
                    SessionRecord {
                        id: session,
                        workspace,
                        title: "Kernel benchmark".into(),
                        created_ms: 1,
                    },
                    1,
                )
            })
            .unwrap();

        for id in 0..population {
            kernel
                .mutate(|tx| {
                    let started = tx.begin_spawn(
                        &human,
                        session,
                        SpawnRequest {
                            program: "/bin/sh".into(),
                            ..SpawnRequest::default()
                        },
                        DriverAdmission::native_pty(),
                        ProcId((id as u128).to_be_bytes()),
                        1,
                    )?;
                    tx.complete_start(started.instance, DriverAdmission::native_pty(), 1)
                })
                .unwrap();
        }

        const ITERATIONS: u32 = 20_000;
        let instance = kernel.resolve_at(host, "p1").unwrap().instance();
        let start = Instant::now();
        for index in 0..ITERATIONS {
            let next = if index % 2 == 0 {
                ProcState::Idle
            } else {
                ProcState::Running
            };
            let mut transaction = kernel.transaction();
            transaction.transition(instance, next, 2).unwrap();
            let delta = transaction.into_delta().unwrap();
            assert_eq!(delta.procs().len(), 1);
            kernel.apply_delta(delta).unwrap();
            black_box(kernel.resolve_at(host, "p1").unwrap());
        }
        println!(
            "{population:>4} Procs: {:?} per verified transition and lookup",
            start.elapsed() / ITERATIONS
        );
    }
}
