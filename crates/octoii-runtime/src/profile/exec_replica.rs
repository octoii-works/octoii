use ed25519_dalek::VerifyingKey;
use octoii_core::SessionId;
use octoii_e2ee::{DeviceRoster, KeyEnvelope, Permission, ScopeId, XWingPublicKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{LocalProfile, ProcVolumeCredentials, invalid};

/// An operator-installed foreign Session grant. The signing authority and
/// recipient envelopes are specific to this Session replica.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecReplicaGrant {
    pub session: SessionId,
    pub authority: String,
    pub rosters: Vec<String>,
    pub envelopes: Vec<String>,
}

impl LocalProfile {
    pub fn exec_agreement_key(&self) -> XWingPublicKey {
        self.recipient.public_key()
    }

    pub fn exec_replica_credentials(
        &self,
        grant: &ExecReplicaGrant,
        volume: [u8; 16],
    ) -> std::io::Result<ProcVolumeCredentials> {
        let wire = |value: &String| hex::decode(value).map_err(std::io::Error::other);
        let rosters = grant
            .rosters
            .iter()
            .map(wire)
            .collect::<std::io::Result<Vec<_>>>()?;
        let encoded = rosters
            .last()
            .ok_or_else(|| invalid("empty exec replica roster"))?;
        let roster = DeviceRoster::decode(encoded).map_err(std::io::Error::other)?;
        let device = self.device_id();
        if roster.scope_id != ScopeId(volume)
            || !roster.devices.get(&device).is_some_and(|member| {
                member.agreement_key == self.exec_agreement_key()
                    && member.permissions.contains(&Permission::Read)
                    && member.permissions.contains(&Permission::Write)
                    && !member.permissions.contains(&Permission::AcquireLease)
                    && !member.permissions.contains(&Permission::Admin)
            })
        {
            return Err(invalid("invalid exec replica membership"));
        }
        let mut authority = [0; 32];
        hex::decode_to_slice(&grant.authority, &mut authority).map_err(std::io::Error::other)?;
        let verifier = VerifyingKey::from_bytes(&authority).map_err(std::io::Error::other)?;
        roster
            .verify_signature(&verifier)
            .map_err(std::io::Error::other)?;
        let mut envelopes = std::collections::BTreeMap::new();
        for wire in grant.envelopes.iter().map(wire) {
            let wire = wire?;
            let envelope = KeyEnvelope::decode(&wire).map_err(std::io::Error::other)?;
            if envelope.scope_id != roster.scope_id
                || envelope.key_epoch > roster.key_epoch
                || envelopes.contains_key(&envelope.key_epoch)
            {
                return Err(invalid("invalid exec replica envelope coordinates"));
            }
            envelope
                .open(&self.recipient, &verifier)
                .map_err(std::io::Error::other)?;
            envelopes.insert(envelope.key_epoch, wire);
        }
        if !envelopes.contains_key(&roster.key_epoch) {
            return Err(invalid("missing current exec replica envelope"));
        }
        Ok(ProcVolumeCredentials {
            volume,
            authority,
            device: device.to_ed25519_bytes(),
            trusted_roster: roster.id().map_err(std::io::Error::other)?.0,
            rosters,
            envelopes: envelopes.into_values().collect(),
            recipient_seed: Zeroizing::new(*super::xwing_seed(&self.recipient)),
            signer: Zeroizing::new(self.identity.to_bytes()),
        })
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use octoii_e2ee::{RosterDevice, ScopeKeyMode};

    use super::*;

    #[tokio::test]
    async fn exec_replica_rejects_lease_authority_and_invalid_recipient_enrollment() {
        let temp = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(&temp.path().join("receiver"))
            .await
            .unwrap();
        let authority = SigningKey::from_bytes(&[9; 32]);
        let volume = [8; 16];
        let mut roster = DeviceRoster::new(ScopeId(volume), 0, 0, ScopeKeyMode::Enveloped);
        for (agreement_key, permissions) in [
            (
                profile.exec_agreement_key(),
                vec![
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                ],
            ),
            (
                profile.exec_agreement_key(),
                vec![Permission::Read, Permission::Write, Permission::Admin],
            ),
            (
                octoii_e2ee::XWingSecretKey::from_seed(&[4; 32])
                    .unwrap()
                    .public_key(),
                vec![Permission::Read, Permission::Write],
            ),
        ] {
            roster.devices.insert(
                profile.device_id(),
                RosterDevice {
                    agreement_key,
                    permissions: permissions.into_iter().collect(),
                },
            );
            roster.sign(&authority).unwrap();
            let grant = ExecReplicaGrant {
                session: SessionId([1; 16]),
                authority: hex::encode(authority.verifying_key().to_bytes()),
                rosters: vec![hex::encode(roster.encode().unwrap())],
                envelopes: Vec::new(),
            };
            let Err(error) = profile.exec_replica_credentials(&grant, volume) else {
                panic!("invalid replica membership accepted");
            };
            assert_eq!(error.to_string(), "invalid exec replica membership");
        }
    }
}
