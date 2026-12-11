//! RFC-0002 §2.1: Two-phase `OCTOII_TOKEN` (`Pending -> Active -> Revoked`) registry
//! for spawned child processes authenticating over the local Unix socket.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;

use octoii_core::{AccessMode, ActorId, Caps, KernelError, NetScope, ProcInstance, SessionId};
use zeroize::Zeroizing;

/// Lifecycle state of a per-process `OCTOII_TOKEN`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcTokenState {
    Pending,
    Active,
    Revoked,
}

/// Authenticated child-process principal resolved from a valid `OCTOII_TOKEN`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcPrincipal {
    pub instance: ProcInstance,
    pub session_id: SessionId,
    pub owner_actor: ActorId,
    pub caps: Caps,
    pub access_mode: AccessMode,
    pub net_scope: NetScope,
    pub allowed_secrets: BTreeSet<String>,
}

struct StoredProcToken {
    principal: ProcPrincipal,
    state: ProcTokenState,
}

/// Thread-safe registry mapping `blake3(OCTOII_TOKEN)` -> two-phase token state.
///
/// Storing only the BLAKE3 digest avoids retaining plaintext bearer tokens in lookup tables.
#[derive(Default)]
pub struct ProcTokenRegistry {
    by_digest: RwLock<BTreeMap<[u8; 32], StoredProcToken>>,
    by_instance: RwLock<BTreeMap<ProcInstance, [u8; 32]>>,
}

impl ProcTokenRegistry {
    /// Issues a fresh 256-bit `OCTOII_TOKEN` in `Pending` state for `instance`.
    ///
    /// Child processes NEVER receive `Caps::ADMIN`, even when spawned by the root owner.
    #[allow(clippy::too_many_arguments)]
    pub fn issue(
        &self,
        instance: ProcInstance,
        session_id: SessionId,
        owner_actor: ActorId,
        caller_caps: Caps,
        access_mode: AccessMode,
        net_scope: NetScope,
        allowed_secrets: BTreeSet<String>,
    ) -> Zeroizing<String> {
        let raw_bytes: [u8; 32] = rand::random();
        let token = Zeroizing::new(hex::encode(raw_bytes));
        let digest = *blake3::hash(token.as_bytes()).as_bytes();

        let effective_caps = caller_caps.difference(Caps::ADMIN);
        let entry = StoredProcToken {
            principal: ProcPrincipal {
                instance,
                session_id,
                owner_actor,
                caps: effective_caps,
                access_mode,
                net_scope,
                allowed_secrets,
            },
            state: ProcTokenState::Pending,
        };

        if let Ok(mut by_digest) = self.by_digest.write() {
            by_digest.insert(digest, entry);
        }
        if let Ok(mut by_inst) = self.by_instance.write() {
            by_inst.insert(instance, digest);
        }
        token
    }

    /// Authenticates `raw_token`, atomically transitioning `Pending -> Active` on first use,
    /// and enforces `required_caps` and session isolation (`CROSS_SESSION` required to leave own session).
    pub fn authenticate(
        &self,
        raw_token: &str,
        required_caps: Caps,
        requested_session: Option<SessionId>,
    ) -> Result<ProcPrincipal, KernelError> {
        if raw_token.is_empty() {
            return Err(KernelError::eperm("empty OCTOII_TOKEN"));
        }
        let digest = *blake3::hash(raw_token.as_bytes()).as_bytes();
        let mut by_digest = self
            .by_digest
            .write()
            .map_err(|_| KernelError::einternal("proc token registry poisoned"))?;
        let Some(entry) = by_digest.get_mut(&digest) else {
            return Err(KernelError::eperm("invalid OCTOII_TOKEN"));
        };
        match entry.state {
            ProcTokenState::Revoked => {
                return Err(KernelError::eperm("OCTOII_TOKEN has been revoked"));
            }
            ProcTokenState::Pending => {
                entry.state = ProcTokenState::Active;
            }
            ProcTokenState::Active => {}
        }
        if !entry.principal.caps.contains(required_caps) {
            return Err(KernelError::eperm(
                "proc token lacks required capability bits",
            ));
        }
        if let Some(sid) = requested_session
            && sid != entry.principal.session_id
            && !entry.principal.caps.contains(Caps::CROSS_SESSION)
        {
            return Err(KernelError::eperm(
                "proc token is restricted to its owning session",
            ));
        }
        Ok(entry.principal.clone())
    }

    /// Returns the current lifecycle state of `instance`'s token (for diagnostics/tests).
    pub fn state_of(&self, instance: ProcInstance) -> Option<ProcTokenState> {
        let digest = *self.by_instance.read().ok()?.get(&instance)?;
        self.by_digest.read().ok()?.get(&digest).map(|e| e.state)
    }

    /// Immediately revokes `instance`'s token (e.g. when the process exits or is stopped).
    pub fn revoke(&self, instance: ProcInstance) {
        let digest = self
            .by_instance
            .read()
            .ok()
            .and_then(|map| map.get(&instance).copied());
        if let Some(d) = digest
            && let Ok(mut by_digest) = self.by_digest.write()
            && let Some(entry) = by_digest.get_mut(&d)
        {
            entry.state = ProcTokenState::Revoked;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{KernelErrorCode, ProcId};

    #[test]
    fn two_phase_proc_token_activates_enforces_scope_and_revokes_instantly() {
        let reg = ProcTokenRegistry::default();
        let inst = ProcInstance {
            proc_id: ProcId([0x11; 16]),
            instance_gen: 1,
        };
        let sid = SessionId([0x22; 16]);
        let other_sid = SessionId([0x33; 16]);
        let owner = ActorId([0x44; 32]);

        let tok = reg.issue(
            inst,
            sid,
            owner,
            Caps::OWNER_FULL,
            AccessMode::Auto,
            NetScope::Full,
            BTreeSet::new(),
        );
        assert_eq!(reg.state_of(inst), Some(ProcTokenState::Pending));

        // First valid call transitions Pending -> Active and strips ADMIN.
        let p = reg
            .authenticate(&tok, Caps::READ.union(Caps::SEND), Some(sid))
            .unwrap();
        assert_eq!(p.instance, inst);
        assert_eq!(p.session_id, sid);
        assert!(!p.caps.contains(Caps::ADMIN));
        assert_eq!(reg.state_of(inst), Some(ProcTokenState::Active));

        // ADMIN is always denied for child procs.
        let err_admin = reg
            .authenticate(&tok, Caps::ADMIN, Some(sid))
            .unwrap_err();
        assert_eq!(err_admin.code, KernelErrorCode::Eperm);

        // Without CROSS_SESSION, another session is rejected.
        let inst_scoped = ProcInstance {
            proc_id: ProcId([0x12; 16]),
            instance_gen: 1,
        };
        let scoped_tok = reg.issue(
            inst_scoped,
            sid,
            owner,
            Caps::READ.union(Caps::SEND),
            AccessMode::ReadOnly,
            NetScope::None,
            BTreeSet::new(),
        );
        let err_cross = reg
            .authenticate(&scoped_tok, Caps::READ, Some(other_sid))
            .unwrap_err();
        assert_eq!(err_cross.code, KernelErrorCode::Eperm);

        // Instant revocation blocks all subsequent calls.
        reg.revoke(inst);
        assert_eq!(reg.state_of(inst), Some(ProcTokenState::Revoked));
        let err_revoked = reg.authenticate(&tok, Caps::READ, Some(sid)).unwrap_err();
        assert_eq!(err_revoked.code, KernelErrorCode::Eperm);
    }
}
