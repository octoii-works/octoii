//! RFC-0002 Ring 0 microkernel primitives: 9 canonical error codes, multi-mount `FsScope`,
//! Ed25519 chained `CapabilityGrant` & instant revocation, `Ring0Session` CAS lifecycle,
//! `SizeOwnerQueue`, O(depth) `WaitGraph` deadlock detection, and `HostPressurePolicy`.

pub mod error;
pub mod fs_scope;
pub mod grant;
pub mod proc;
pub mod session;

pub use error::{KernelError, KernelErrorCode};
pub use fs_scope::{FsScope, MountMode, VerifiedMount, normalize_absolute};
pub use grant::{
    ActorId, Caps, GrantBudget, GrantClaims, GrantId, GrantScope, NetScope, RevocationTable,
    SignedGrant, verify_grant_chain,
};
pub use proc::{
    BlockedKind, ExitReason, HostPressureLevel, ParentExitPolicy, PressureAction,
    PressureResource, ProcActivity, ProcIo, ProcResourceUsage, SizeClaimMode, SizeOwnerQueue,
    SizeOwnerSnapshot, WaitGraph, decide_pressure_action,
};
pub use session::{Ring0Session, SessionStatus};

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    use ed25519_dalek::SigningKey;

    use crate::{AccessMode, GateError, HostId, ProcId, PtySize, SessionId, TerminalAttachmentId};

    use super::*;

    fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    #[test]
    fn canonical_error_mapping_covers_all_9_codes() {
        assert_eq!(KernelErrorCode::from(&GateError::Unauthorized), KernelErrorCode::Eperm);
        assert_eq!(KernelErrorCode::from(&GateError::UnknownProc), KernelErrorCode::Enoent);
        assert_eq!(KernelErrorCode::from(&GateError::AlreadyExists), KernelErrorCode::Eexist);
        assert_eq!(KernelErrorCode::from(&GateError::Stopping), KernelErrorCode::Ebusy);
        assert_eq!(KernelErrorCode::from(&GateError::WaitTimedOut), KernelErrorCode::Etimedout);
        assert_eq!(KernelErrorCode::from(&GateError::StaleInstance), KernelErrorCode::ErevConflict);
        assert_eq!(
            KernelErrorCode::from(&GateError::TurnBudgetExceeded { used: 5, limit: 5 }),
            KernelErrorCode::Enospc
        );
        assert_eq!(KernelError::edeadlk("cycle").code, KernelErrorCode::Edeadlk);
        assert_eq!(KernelError::einternal("boom").code, KernelErrorCode::Einternal);
    }

    #[test]
    fn fs_scope_enforces_monotonic_attenuation_and_traversal_safety() {
        let parent = FsScope::new(
            PathBuf::from("/workspace/app"),
            vec![
                VerifiedMount::new(PathBuf::from("/workspace/app"), 1, 10, MountMode::ReadWrite).unwrap(),
                VerifiedMount::new(PathBuf::from("/workspace/docs"), 1, 20, MountMode::ReadOnly).unwrap(),
            ],
        )
        .unwrap();

        // Valid subdirectory narrowing + RW -> RO downgrade
        let child_req = FsScope::new(
            PathBuf::from("/workspace/app/src"),
            vec![
                VerifiedMount::new(PathBuf::from("/workspace/app/src"), 1, 11, MountMode::ReadOnly).unwrap(),
                VerifiedMount::new(PathBuf::from("/workspace/docs/rfc"), 1, 21, MountMode::ReadOnly).unwrap(),
            ],
        )
        .unwrap();
        let child = parent.attenuate(&child_req, AccessMode::Auto).unwrap();
        assert!(child.check_path(Path::new("/workspace/app/src/main.rs"), false).is_ok());
        assert_eq!(
            child.check_path(Path::new("/workspace/app/src/main.rs"), true).unwrap_err().code,
            KernelErrorCode::Eperm
        );
        assert_eq!(
            child.check_path(Path::new("/etc/passwd"), false).unwrap_err().code,
            KernelErrorCode::Eperm
        );

        // Escalating ReadOnly parent mount to ReadWrite -> EPERM
        let escalate = FsScope::new(
            PathBuf::from("/workspace/docs"),
            vec![VerifiedMount::new(PathBuf::from("/workspace/docs"), 1, 20, MountMode::ReadWrite).unwrap()],
        )
        .unwrap();
        assert_eq!(
            parent.attenuate(&escalate, AccessMode::Full).unwrap_err().code,
            KernelErrorCode::Eperm
        );

        // Escaping outside parent mounts -> EPERM
        let escape = FsScope::new(
            PathBuf::from("/tmp"),
            vec![VerifiedMount::new(PathBuf::from("/tmp"), 2, 1, MountMode::ReadOnly).unwrap()],
        )
        .unwrap();
        assert_eq!(
            parent.attenuate(&escape, AccessMode::Full).unwrap_err().code,
            KernelErrorCode::Eperm
        );

        // Traversal with `..` rejected
        assert_eq!(
            normalize_absolute(Path::new("/workspace/app/../../etc/passwd")).unwrap_err().code,
            KernelErrorCode::Eperm
        );

        // AccessMode::ReadOnly forces every mount to ReadOnly
        let clamped = parent.clamp_access_mode(AccessMode::ReadOnly);
        assert!(clamped.mounts.iter().all(|m| m.mode == MountMode::ReadOnly));
    }

    #[test]
    fn grant_chain_enforces_signatures_attenuation_and_instant_revocation() {
        let owner_sk = signing_key(1);
        let teammate_sk = signing_key(2);
        let bridge_sk = signing_key(3);
        let owner_id = ActorId::from_verifying_key(&owner_sk.verifying_key());
        let teammate_id = ActorId::from_verifying_key(&teammate_sk.verifying_key());
        let bridge_id = ActorId::from_verifying_key(&bridge_sk.verifying_key());
        let sess_a = SessionId([0xAA; 16]);
        let sess_b = SessionId([0xBB; 16]);
        let node = HostId([0x11; 32]);

        let g1_claims = GrantClaims {
            id: GrantId([1; 16]),
            parent_grant_id: None,
            issuer: owner_id,
            subject: teammate_id,
            caps: Caps::READ.union(Caps::SEND).union(Caps::APPROVE),
            scope: GrantScope {
                sessions: Some(BTreeSet::from([sess_a])),
                net_scope: NetScope::ProxyOnly,
                max_access: AccessMode::Ask,
                allowed_nodes: Some(BTreeSet::from([node])),
                ..GrantScope::default()
            },
            budget: GrantBudget {
                max_depth: 2,
                max_concurrent_children: 4,
                max_total_spawns: 16,
                idle_ttl_secs: Some(3600),
            },
            issued_ms: 1_000,
            expires_ms: Some(10_000),
        };
        let g1 = SignedGrant::sign(g1_claims.clone(), &owner_sk).unwrap();

        // Delegated narrower grant g2 (teammate -> bridge: READ|SEND, no APPROVE, shorter TTL)
        let g2_claims = GrantClaims {
            id: GrantId([2; 16]),
            parent_grant_id: Some(g1_claims.id),
            issuer: teammate_id,
            subject: bridge_id,
            caps: Caps::CHANNEL_BRIDGE,
            scope: GrantScope {
                sessions: Some(BTreeSet::from([sess_a])),
                net_scope: NetScope::None,
                max_access: AccessMode::ReadOnly,
                allowed_nodes: Some(BTreeSet::from([node])),
                ..GrantScope::default()
            },
            budget: GrantBudget {
                max_depth: 1,
                max_concurrent_children: 2,
                max_total_spawns: 4,
                idle_ttl_secs: Some(600),
            },
            issued_ms: 2_000,
            expires_ms: Some(8_000),
        };
        let g2 = SignedGrant::sign(g2_claims.clone(), &teammate_sk).unwrap();

        let mut revocations = RevocationTable::default();
        // Valid chain on sess_a
        assert!(verify_grant_chain(
            owner_id,
            &[g1.clone(), g2.clone()],
            &revocations,
            5_000,
            Caps::SEND,
            Some(sess_a),
            Some(node),
        )
        .is_ok());

        // Missing APPROVE on g2 -> EPERM
        assert_eq!(
            verify_grant_chain(
                owner_id,
                &[g1.clone(), g2.clone()],
                &revocations,
                5_000,
                Caps::APPROVE,
                Some(sess_a),
                Some(node),
            )
            .unwrap_err()
            .code,
            KernelErrorCode::Eperm
        );

        // Wrong session (sess_b) -> EPERM
        assert_eq!(
            verify_grant_chain(
                owner_id,
                &[g1.clone(), g2.clone()],
                &revocations,
                5_000,
                Caps::READ,
                Some(sess_b),
                Some(node),
            )
            .unwrap_err()
            .code,
            KernelErrorCode::Eperm
        );

        // Expired -> EPERM
        assert_eq!(
            verify_grant_chain(
                owner_id,
                &[g1.clone(), g2.clone()],
                &revocations,
                8_000,
                Caps::READ,
                Some(sess_a),
                Some(node),
            )
            .unwrap_err()
            .code,
            KernelErrorCode::Eperm
        );

        // Escalated NetScope (ProxyOnly -> Full) rejected
        let mut escalated = g2_claims.clone();
        escalated.scope.net_scope = NetScope::Full;
        let g2_bad = SignedGrant::sign(escalated, &teammate_sk).unwrap();
        assert_eq!(
            verify_grant_chain(
                owner_id,
                &[g1.clone(), g2_bad],
                &revocations,
                5_000,
                Caps::READ,
                Some(sess_a),
                Some(node),
            )
            .unwrap_err()
            .code,
            KernelErrorCode::Eperm
        );

        // Instant revocation of parent grant immediately invalidates child chain
        revocations.revoke_grant(g1_claims.id);
        assert_eq!(
            verify_grant_chain(
                owner_id,
                &[g1, g2],
                &revocations,
                5_000,
                Caps::READ,
                Some(sess_a),
                Some(node),
            )
            .unwrap_err()
            .code,
            KernelErrorCode::Eperm
        );
    }

    #[test]
    fn session_cas_and_lifecycle_transitions() {
        let mut sess = Ring0Session::open(
            SessionId([7; 16]),
            HostId([9; 32]),
            FsScope::empty(PathBuf::from("/tmp")).unwrap(),
            100,
        );
        assert_eq!(sess.status, SessionStatus::Active);
        assert_eq!(sess.rev, 1);

        // Optimistic CAS succeeds on matching rev and rejects stale rev
        let rev2 = sess.update_metadata(1, b"{}".to_vec(), 200).unwrap();
        assert_eq!(rev2, 2);
        assert_eq!(
            sess.update_metadata(1, b"stale".to_vec(), 250).unwrap_err().code,
            KernelErrorCode::ErevConflict
        );

        // Archive -> Reopen -> Delete (tombstone is irreversible)
        sess.archive(300).unwrap();
        assert_eq!(sess.status, SessionStatus::Archived);
        sess.reopen(400).unwrap();
        assert_eq!(sess.status, SessionStatus::Active);
        sess.delete(500).unwrap();
        assert_eq!(sess.status, SessionStatus::Deleted);
        assert_eq!(sess.reopen(600).unwrap_err().code, KernelErrorCode::Enoent);
    }

    #[test]
    fn size_owner_queue_decouples_input_and_prevents_sigwinch_ping_pong() {
        let mac = TerminalAttachmentId(1);
        let iphone = TerminalAttachmentId(2);
        let viewer = TerminalAttachmentId(3);
        let mac_size = PtySize { cols: 160, rows: 48 };
        let phone_size = PtySize { cols: 52, rows: 32 };
        let mut q = SizeOwnerQueue::new(PtySize::default());

        // Read-only viewer cannot claim size
        assert_eq!(
            q.claim(viewer, false, SizeClaimMode::Request, mac_size).unwrap_err().code,
            KernelErrorCode::Eperm
        );

        // Mac claims when vacant -> becomes owner and resizes
        let (snap, resized) = q.claim(mac, true, SizeClaimMode::Request, mac_size).unwrap();
        assert_eq!(snap.owner, Some(mac));
        assert_eq!(snap.size, mac_size);
        assert!(resized);

        // iPhone opens pane with Request -> queues politely without resizing Mac!
        let (snap, resized) = q.claim(iphone, true, SizeClaimMode::Request, phone_size).unwrap();
        assert_eq!(snap.owner, Some(mac));
        assert_eq!(snap.size, mac_size);
        assert!(!resized);

        // Mac locks/blurs -> auto-releases -> iPhone promoted automatically
        let (snap, resized) = q.release(mac);
        assert_eq!(snap.owner, Some(iphone));
        assert_eq!(snap.size, phone_size);
        assert!(resized);

        // Mac explicitly clicks "Fit this screen" (Take) -> preempts iPhone cleanly
        let (snap, resized) = q.claim(mac, true, SizeClaimMode::Take, mac_size).unwrap();
        assert_eq!(snap.owner, Some(mac));
        assert_eq!(snap.size, mac_size);
        assert!(resized);

        // When Mac later releases, iPhone was NOT auto-requeued (no ping-pong)
        let (snap, resized) = q.release(mac);
        assert_eq!(snap.owner, None);
        assert!(!resized);
    }

    #[test]
    fn wait_graph_detects_direct_and_transitive_edeadlk_cycles() {
        let a = ProcId([1; 16]);
        let b = ProcId([2; 16]);
        let c = ProcId([3; 16]);
        let mut wg = WaitGraph::default();

        // Self-wait rejected
        assert_eq!(wg.register_wait(a, [a]).unwrap_err().code, KernelErrorCode::Edeadlk);

        // A -> B -> C ok
        wg.register_wait(a, [b]).unwrap();
        wg.register_wait(b, [c]).unwrap();

        // C -> A creates 3-hop cycle -> EDEADLK
        assert_eq!(wg.register_wait(c, [a]).unwrap_err().code, KernelErrorCode::Edeadlk);

        // Once B stops waiting on C, C -> A is legal
        wg.clear_waiter(b);
        wg.register_wait(c, [a]).unwrap();
    }

    #[test]
    fn host_pressure_guard_protects_focused_terminal() {
        let focused = ProcId([1; 16]);
        let bg_heavy = ProcId([2; 16]);
        let bg_light = ProcId([3; 16]);
        let procs = vec![
            ProcResourceUsage {
                proc_id: focused,
                rss_bytes: 4_000_000_000,
                cpu_permille: 900,
                focused: true,
                paused: false,
            },
            ProcResourceUsage {
                proc_id: bg_heavy,
                rss_bytes: 2_000_000_000,
                cpu_permille: 800,
                focused: false,
                paused: false,
            },
            ProcResourceUsage {
                proc_id: bg_light,
                rss_bytes: 200_000_000,
                cpu_permille: 100,
                focused: false,
                paused: false,
            },
        ];

        // Critical memory kills heaviest unfocused background proc, NEVER the heavier focused terminal!
        assert_eq!(
            decide_pressure_action(HostPressureLevel::Critical, PressureResource::Memory, false, &procs),
            PressureAction::Kill(bg_heavy)
        );
        // Critical CPU/IO freezes heaviest unfocused background proc
        assert_eq!(
            decide_pressure_action(HostPressureLevel::Critical, PressureResource::CpuIo, false, &procs),
            PressureAction::Freeze(bg_heavy)
        );
        // Critical Disk pauses non-critical writes
        assert_eq!(
            decide_pressure_action(HostPressureLevel::Critical, PressureResource::Disk, false, &procs),
            PressureAction::PauseNonCriticalWrites
        );
        // Notify-only mode never kills/freezes
        assert_eq!(
            decide_pressure_action(HostPressureLevel::Critical, PressureResource::Memory, true, &procs),
            PressureAction::NotifyAndBackoff
        );
        // If ONLY focused proc exists, Critical Memory still refuses to auto-kill it
        assert_eq!(
            decide_pressure_action(HostPressureLevel::Critical, PressureResource::Memory, false, &procs[..1]),
            PressureAction::NotifyAndBackoff
        );
    }
}
