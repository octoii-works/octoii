//! Human-signed approval policy for a managed execution scope.

use octoii_e2ee::{ApprovalContext, DeviceId, ScopeId, SignedApproval};

use crate::{
    frame::{RemoteEffectKey, RemoteError},
    managed::StartAuthorization,
};

/// Requires a signature from a human device trusted by the execution host.
///
/// Construct the gate from local trusted configuration. The managed server
/// provides the digest of the launch it will execute and its trusted clock.
#[derive(Clone, Copy, Debug)]
pub struct ApprovalGate {
    scope_id: ScopeId,
    trusted_human: DeviceId,
}

impl ApprovalGate {
    pub fn new(scope_id: ScopeId, trusted_human: DeviceId) -> Self {
        Self {
            scope_id,
            trusted_human,
        }
    }
}

impl StartAuthorization for ApprovalGate {
    fn authorize(
        &mut self,
        key: &RemoteEffectKey,
        action_digest: [u8; 32],
        encoded_approval: &[u8],
        trusted_now_ms: u64,
    ) -> Result<(), RemoteError> {
        if key.scope_id != self.scope_id.0 {
            return Err(RemoteError::Unauthorized);
        }

        let approval =
            SignedApproval::decode(encoded_approval).map_err(|_| RemoteError::Unauthorized)?;
        let context = ApprovalContext {
            scope_id: self.scope_id,
            epoch: key.fencing_epoch,
            effect_id: key.effect_id,
            action_digest,
            signer: self.trusted_human,
        };
        approval
            .verify(&context, trusted_now_ms)
            .map_err(|_| RemoteError::Unauthorized)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::frame::{ManagedLaunch, managed_action_digest};
    use octoii_sandbox::{CommandSpec, PtySize};

    const SCOPE: ScopeId = ScopeId([1; 16]);
    const KEY: RemoteEffectKey = RemoteEffectKey {
        scope_id: SCOPE.0,
        effect_id: [2; 16],
        idempotency_key: [3; 16],
        fencing_epoch: 4,
    };
    const EXPIRES_AT: u64 = 500;

    fn command() -> CommandSpec {
        CommandSpec {
            program: "/workspace/bin/demo".into(),
            args: vec!["example".into()],
            env: BTreeMap::from([("LANG".into(), "C".into())]),
            cwd: Some("/workspace".into()),
        }
    }

    fn signer() -> SigningKey {
        SigningKey::from_bytes(&[5; 32])
    }

    fn device(key: &SigningKey) -> DeviceId {
        DeviceId::from_ed25519_key(&key.verifying_key())
    }

    fn signed_approval(
        key: &RemoteEffectKey,
        launch: &ManagedLaunch,
        signer: &SigningKey,
    ) -> Vec<u8> {
        let mut approval = SignedApproval {
            version: SignedApproval::VERSION,
            scope_id: ScopeId(key.scope_id),
            epoch: key.fencing_epoch,
            effect_id: key.effect_id,
            action_digest: managed_action_digest(key, launch).unwrap(),
            expires_at: EXPIRES_AT,
            writer: device(signer),
            signature: [0; 64],
        };
        approval.sign(signer).unwrap();
        approval.encode().unwrap()
    }

    fn authorize(
        gate: &mut ApprovalGate,
        key: &RemoteEffectKey,
        launch: &ManagedLaunch,
        approval: &[u8],
        now_ms: u64,
    ) -> Result<(), RemoteError> {
        let digest = managed_action_digest(key, launch).unwrap();
        gate.authorize(key, digest, approval, now_ms)
    }

    #[test]
    fn accepts_the_trusted_humans_exact_operation_before_expiry() {
        let signer = signer();
        let mut gate = ApprovalGate::new(SCOPE, device(&signer));
        let launch = ManagedLaunch::pipes(command());
        let approval = signed_approval(&KEY, &launch, &signer);

        assert_eq!(
            authorize(&mut gate, &KEY, &launch, &approval, EXPIRES_AT - 1),
            Ok(())
        );
        assert_eq!(
            authorize(&mut gate, &KEY, &launch, &approval, EXPIRES_AT),
            Err(RemoteError::Unauthorized)
        );
    }

    #[test]
    fn rejects_changes_to_the_command_or_its_managed_execution_key() {
        let signer = signer();
        let mut gate = ApprovalGate::new(SCOPE, device(&signer));
        let command = command();
        let launch = ManagedLaunch::pipes(command.clone());
        let approval = signed_approval(&KEY, &launch, &signer);

        for modified in [
            CommandSpec {
                program: "/workspace/bin/other".into(),
                ..command.clone()
            },
            CommandSpec {
                args: vec!["changed".into()],
                ..command.clone()
            },
            CommandSpec {
                env: BTreeMap::new(),
                ..command.clone()
            },
            CommandSpec {
                cwd: None,
                ..command.clone()
            },
        ] {
            assert_eq!(
                authorize(
                    &mut gate,
                    &KEY,
                    &ManagedLaunch::pipes(modified),
                    &approval,
                    EXPIRES_AT - 1
                ),
                Err(RemoteError::Unauthorized)
            );
        }

        for modified in [
            RemoteEffectKey {
                scope_id: [6; 16],
                ..KEY
            },
            RemoteEffectKey {
                effect_id: [7; 16],
                ..KEY
            },
            RemoteEffectKey {
                idempotency_key: [8; 16],
                ..KEY
            },
            RemoteEffectKey {
                fencing_epoch: 9,
                ..KEY
            },
        ] {
            assert_eq!(
                authorize(&mut gate, &modified, &launch, &approval, EXPIRES_AT - 1),
                Err(RemoteError::Unauthorized)
            );
        }
    }

    #[test]
    fn approval_binds_pty_mode_and_both_initial_dimensions() {
        let signer = signer();
        let mut gate = ApprovalGate::new(SCOPE, device(&signer));
        let command = command();
        let size = PtySize { rows: 24, cols: 80 };
        let launch = ManagedLaunch::pty(command.clone(), size);
        let pty_approval = signed_approval(&KEY, &launch, &signer);
        let pipe_launch = ManagedLaunch::pipes(command.clone());
        let pipe_approval = signed_approval(&KEY, &pipe_launch, &signer);
        let now = EXPIRES_AT - 1;
        assert_eq!(
            authorize(&mut gate, &KEY, &launch, &pty_approval, now),
            Ok(())
        );
        assert_eq!(
            authorize(&mut gate, &KEY, &pipe_launch, &pipe_approval, now),
            Ok(())
        );
        for (mismatched, approval) in [
            (pipe_launch, &pty_approval),
            (launch, &pipe_approval),
            (
                ManagedLaunch::pty(command.clone(), PtySize { rows: 25, ..size }),
                &pty_approval,
            ),
            (
                ManagedLaunch::pty(command, PtySize { cols: 81, ..size }),
                &pty_approval,
            ),
        ] {
            assert_eq!(
                authorize(&mut gate, &KEY, &mismatched, approval, now),
                Err(RemoteError::Unauthorized)
            );
        }
    }

    #[test]
    fn rejects_foreign_scope_and_signer_as_well_as_invalid_envelopes() {
        let signer = signer();
        let outsider = SigningKey::from_bytes(&[6; 32]);
        let mut gate = ApprovalGate::new(SCOPE, device(&signer));
        let launch = ManagedLaunch::pipes(command());
        let foreign_key = RemoteEffectKey {
            scope_id: [7; 16],
            ..KEY
        };
        let foreign_scope = signed_approval(&foreign_key, &launch, &signer);
        assert_eq!(
            authorize(
                &mut gate,
                &foreign_key,
                &launch,
                &foreign_scope,
                EXPIRES_AT - 1
            ),
            Err(RemoteError::Unauthorized)
        );

        let outsider_approval = signed_approval(&KEY, &launch, &outsider);
        let approval = signed_approval(&KEY, &launch, &signer);
        let mut tampered = approval.clone();
        *tampered.last_mut().unwrap() ^= 1;
        for rejected in [
            outsider_approval.as_slice(),
            tampered.as_slice(),
            &approval[..approval.len() - 1],
            &[],
        ] {
            assert_eq!(
                authorize(&mut gate, &KEY, &launch, rejected, EXPIRES_AT - 1),
                Err(RemoteError::Unauthorized)
            );
        }
    }
}
