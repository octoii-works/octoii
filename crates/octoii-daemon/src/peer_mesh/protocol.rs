//! Proc-bound request authentication for `octoii/exec/v1`.

use bytes::Bytes;
use ed25519_dalek::{Signature, Signer, SigningKey};
use octoii_core::{AccessMode, HostId, ProcInstance, SessionId, WorkspaceId};
use octoii_exec_proto::frame::{MAX_REMOTE_FRAME_LEN, RemoteEffectKey, RemoteFrame};
use octoii_storage::codec::{RecordFamily, VersionedRecord, families};
use serde::{Deserialize, Serialize};

const VERSION: u8 = 1;
const MAX_ENVELOPE_BYTES: usize = 16 * 1024 * 1024;
const EXIT_TAG: &[u8] = b"octoii/exec/v1/exit\0";

/// Published under the fenced `authority` key in the origin's Session volume.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExecAuthority {
    pub writer: HostId,
    pub writer_generation: u64,
    pub lease_epoch: u64,
}

impl VersionedRecord for ExecAuthority {
    const FAMILY: RecordFamily = families::EXEC_AUTHORITY;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExecTarget {
    pub executor: HostId,
    pub session: SessionId,
    pub volume: [u8; 16],
    pub workspace: WorkspaceId,
    pub checkout_generation: u64,
    pub instance: ProcInstance,
}

impl ExecTarget {
    /// One managed launch per Proc instance, with a stable key for retries.
    pub fn effect_key(&self, fencing_epoch: u64) -> RemoteEffectKey {
        let mut digest = blake3::Hasher::new_derive_key("octoii/exec/v1/proc-effect");
        digest.update(&self.executor.0);
        digest.update(&self.session.0);
        digest.update(&self.volume);
        digest.update(&self.workspace.0);
        digest.update(&self.instance.proc_id.0);
        digest.update(&self.instance.instance_gen.to_le_bytes());
        let key = digest.finalize();
        let (effect_id, idempotency_key) = key.as_bytes().split_at(16);
        RemoteEffectKey {
            scope_id: self.volume,
            effect_id: effect_id.try_into().expect("16-byte dispatch ID"),
            idempotency_key: idempotency_key.try_into().expect("16-byte idempotency key"),
            fencing_epoch,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OriginFence {
    pub authority: ExecAuthority,
    pub target: ExecTarget,
    pub caller_ceiling: AccessMode,
    pub expires_ms: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecProtocolError {
    #[error("the remote execution envelope is invalid")]
    InvalidEnvelope,
    #[error("the origin signature is invalid")]
    InvalidSignature,
    #[error("the origin fence expired")]
    Expired,
    #[error(transparent)]
    Frame(#[from] octoii_sandbox::SandboxError),
}

/// Carries the exact sandbox request bytes so the signature covers the action,
/// the request ID and any managed-start approval without re-encoding them.
#[derive(Serialize, Deserialize)]
pub struct ExecRequest {
    version: u8,
    fence: OriginFence,
    signature: [[u8; 32]; 2],
    frame: Bytes,
}

impl ExecRequest {
    pub fn sign(
        fence: OriginFence,
        challenge: &[u8; 32],
        signer: &SigningKey,
        frame: &RemoteFrame,
    ) -> Result<Self, ExecProtocolError> {
        if !fence
            .authority
            .writer
            .matches_verifying_key(&signer.verifying_key())
        {
            return Err(ExecProtocolError::InvalidSignature);
        }
        let mut request = Self {
            version: VERSION,
            fence,
            signature: [[0; 32]; 2],
            frame: frame.encode()?,
        };
        let signature = signer.sign(&request.digest(challenge)?).to_bytes();
        request
            .signature
            .as_flattened_mut()
            .copy_from_slice(&signature);
        Ok(request)
    }

    pub fn encode(&self) -> Result<Bytes, ExecProtocolError> {
        let wire = postcard::to_stdvec(self).map_err(|_| ExecProtocolError::InvalidEnvelope)?;
        if wire.len() > MAX_ENVELOPE_BYTES {
            return Err(ExecProtocolError::InvalidEnvelope);
        }
        Ok(wire.into())
    }

    pub fn decode(wire: &[u8]) -> Result<Self, ExecProtocolError> {
        if wire.len() > MAX_ENVELOPE_BYTES {
            return Err(ExecProtocolError::InvalidEnvelope);
        }
        let (request, remainder) = postcard::take_from_bytes::<Self>(wire)
            .map_err(|_| ExecProtocolError::InvalidEnvelope)?;
        if !remainder.is_empty()
            || request.version != VERSION
            || request.frame.len() > MAX_REMOTE_FRAME_LEN
        {
            return Err(ExecProtocolError::InvalidEnvelope);
        }
        Ok(request)
    }

    /// `peer` and `challenge` come from the receiver's authenticated connection.
    pub fn verify(
        self,
        peer: HostId,
        challenge: &[u8; 32],
        now_ms: u64,
    ) -> Result<(OriginFence, RemoteFrame), ExecProtocolError> {
        if self.fence.authority.writer != peer {
            return Err(ExecProtocolError::InvalidSignature);
        }
        let verifier = peer
            .verifying_key()
            .map_err(|_| ExecProtocolError::InvalidSignature)?;
        let signature = Signature::from_slice(self.signature.as_flattened())
            .map_err(|_| ExecProtocolError::InvalidSignature)?;
        verifier
            .verify_strict(&self.digest(challenge)?, &signature)
            .map_err(|_| ExecProtocolError::InvalidSignature)?;
        if self.fence.expires_ms <= now_ms {
            return Err(ExecProtocolError::Expired);
        }
        let frame = RemoteFrame::decode(self.frame)?;
        if !matches!(frame, RemoteFrame::Request { .. }) {
            return Err(ExecProtocolError::InvalidEnvelope);
        }
        Ok((self.fence, frame))
    }

    fn digest(&self, challenge: &[u8; 32]) -> Result<[u8; 32], ExecProtocolError> {
        let context = postcard::to_stdvec(&(self.version, &self.fence))
            .map_err(|_| ExecProtocolError::InvalidEnvelope)?;
        let mut digest = blake3::Hasher::new_derive_key("octoii/exec/v1/origin-fence");
        digest.update(challenge);
        digest.update(&context);
        digest.update(&self.frame);
        Ok(*digest.finalize().as_bytes())
    }
}

/// Terminal evidence produced by the exact execution host after journaling exit.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExecExit {
    pub target: ExecTarget,
    pub authority: ExecAuthority,
    pub action_digest: [u8; 32],
    pub observed_ms: u64,
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ExecExit {
    pub fn is_payload(payload: &[u8]) -> bool {
        payload.starts_with(EXIT_TAG)
    }

    pub fn sign(&self, signer: &SigningKey) -> Result<Bytes, ExecProtocolError> {
        if !self
            .target
            .executor
            .matches_verifying_key(&signer.verifying_key())
        {
            return Err(ExecProtocolError::InvalidSignature);
        }
        let mut wire = EXIT_TAG.to_vec();
        let body = postcard::to_stdvec(self).map_err(|_| ExecProtocolError::InvalidEnvelope)?;
        wire.extend_from_slice(&body);
        let signature = signer.sign(&wire);
        wire.extend_from_slice(&signature.to_bytes());
        Ok(Bytes::from(wire))
    }

    pub fn verify(payload: &[u8], sender: HostId) -> Result<Self, ExecProtocolError> {
        if !Self::is_payload(payload) || payload.len() > 512 {
            return Err(ExecProtocolError::InvalidEnvelope);
        }
        let (signed, signature) = payload
            .split_last_chunk::<64>()
            .ok_or(ExecProtocolError::InvalidEnvelope)?;
        let verifier = sender
            .verifying_key()
            .map_err(|_| ExecProtocolError::InvalidSignature)?;
        verifier
            .verify_strict(signed, &Signature::from_bytes(signature))
            .map_err(|_| ExecProtocolError::InvalidSignature)?;
        let body = signed
            .strip_prefix(EXIT_TAG)
            .ok_or(ExecProtocolError::InvalidEnvelope)?;
        let (event, trailing) = postcard::take_from_bytes::<Self>(body)
            .map_err(|_| ExecProtocolError::InvalidEnvelope)?;
        if !trailing.is_empty() || event.target.executor != sender {
            return Err(ExecProtocolError::InvalidEnvelope);
        }
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::ProcId;
    use octoii_exec_proto::frame::RemoteRequest;

    #[test]
    fn rejects_replayed_and_tampered_origin_fences() {
        let key = SigningKey::from_bytes(&[1; 32]);
        let peer = HostId::from_verifying_key(&key.verifying_key());
        let target = ExecTarget {
            executor: HostId([2; 32]),
            session: SessionId([3; 16]),
            volume: [4; 16],
            workspace: WorkspaceId([5; 16]),
            checkout_generation: 2,
            instance: ProcInstance {
                proc_id: ProcId([6; 16]),
                instance_gen: 7,
            },
        };
        let fence = OriginFence {
            authority: ExecAuthority {
                writer: peer,
                writer_generation: 8,
                lease_epoch: 9,
            },
            target,
            caller_ceiling: AccessMode::Full,
            expires_ms: 101,
        };
        let frame = RemoteFrame::Request {
            id: 1,
            request: RemoteRequest::Poll {
                key: target.effect_key(fence.authority.lease_epoch),
            },
        };
        let challenge = [10; 32];
        let signed = || ExecRequest::sign(fence, &challenge, &key, &frame).unwrap();
        assert!(matches!(
            signed().verify(peer, &[11; 32], 100),
            Err(ExecProtocolError::InvalidSignature)
        ));
        assert!(matches!(
            signed().verify(HostId([12; 32]), &challenge, 100),
            Err(ExecProtocolError::InvalidSignature)
        ));
        assert!(matches!(
            signed().verify(peer, &challenge, 101),
            Err(ExecProtocolError::Expired)
        ));

        let mut request = signed();
        request.fence.authority.writer_generation += 1;
        assert!(matches!(
            request.verify(peer, &challenge, 100),
            Err(ExecProtocolError::InvalidSignature)
        ));
        let mut request = signed();
        request.fence.target.instance.instance_gen += 1;
        assert!(matches!(
            request.verify(peer, &challenge, 100),
            Err(ExecProtocolError::InvalidSignature)
        ));
        let mut request = signed();
        request.frame = RemoteFrame::Request {
            id: 2,
            request: RemoteRequest::Poll {
                key: target.effect_key(fence.authority.lease_epoch),
            },
        }
        .encode()
        .unwrap();
        assert!(matches!(
            request.verify(peer, &challenge, 100),
            Err(ExecProtocolError::InvalidSignature)
        ));
        let mut wire = signed().encode().unwrap().to_vec();
        wire.push(0);
        assert!(matches!(
            ExecRequest::decode(&wire),
            Err(ExecProtocolError::InvalidEnvelope)
        ));

        let executor = SigningKey::from_bytes(&[2; 32]);
        let receiver = HostId::from_verifying_key(&executor.verifying_key());
        let exit = ExecExit {
            target: ExecTarget {
                executor: receiver,
                ..target
            },
            authority: fence.authority,
            action_digest: [16; 32],
            observed_ms: 100,
            code: Some(0),
            signal: None,
        };
        let mut wire = exit.sign(&executor).unwrap().to_vec();
        assert!(matches!(
            ExecExit::verify(&wire, peer),
            Err(ExecProtocolError::InvalidSignature)
        ));
        wire[EXIT_TAG.len()] ^= 1;
        assert!(matches!(
            ExecExit::verify(&wire, receiver),
            Err(ExecProtocolError::InvalidSignature)
        ));
    }
}
