use octoii_durable_contract::{ActorKind, AuthContext};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use octoii_durable_contract::{CapabilityDecision, EffectLevel, EndpointDescriptor, EndpointKind};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use octoii_durable_server::{CapabilityGuard, DefaultCapabilityGuard};
use octoii_e2ee::{
    AuthVerifier, Permission, RequestContext, RequestReplayError, RequestReplayGuard,
    SignedRequest, VerifiedActor,
};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use octoii_e2ee::{DeviceId, ScopeId};

/// Decrypted authorization policy supplied by the trusted execution host.
#[derive(Clone, Debug)]
pub struct CapabilityPolicy {
    actor: ActorKind,
    scopes: Vec<String>,
}

impl CapabilityPolicy {
    pub fn new(actor: ActorKind, scopes: Vec<String>) -> Self {
        Self { actor, scopes }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CapabilityError {
    #[error(transparent)]
    Request(#[from] RequestReplayError),
    #[error("verified identity does not match the signed scope and writer")]
    IdentityMismatch,
    #[error("no capability policy for this verified actor")]
    MissingPolicy,
}

/// Maps an authenticated scope identity to its current plaintext policy.
/// Use the returned context only for the operation bound by the signed request.
pub struct CapabilityBridge<P> {
    lookup: P,
}

impl<P: Fn(VerifiedActor) -> Option<CapabilityPolicy>> CapabilityBridge<P> {
    pub fn new(lookup: P) -> Self {
        Self { lookup }
    }

    /// The host supplies the expected operation and digest from trusted routing
    /// and payload inputs. A request must be verified before it gains a context.
    pub fn bind_request(
        &self,
        replay: &mut RequestReplayGuard,
        verifier: &(impl AuthVerifier + ?Sized),
        request: &SignedRequest,
        expected: &RequestContext,
        now_ms: u64,
    ) -> Result<AuthContext, CapabilityError> {
        let actor = replay.verify_and_record(verifier, request, expected, now_ms)?;
        if actor.scope_id != expected.scope_id || actor.device_id != request.writer {
            return Err(CapabilityError::IdentityMismatch);
        }
        let policy = self.policy(actor).ok_or(CapabilityError::MissingPolicy)?;
        Ok(AuthContext {
            subject: Some(subject(actor, expected.required)),
            actor: policy.actor,
            scopes: policy.scopes,
        })
    }

    fn policy(&self, actor: VerifiedActor) -> Option<CapabilityPolicy> {
        (self.lookup)(actor).filter(|policy| policy.actor != ActorKind::Anonymous)
    }
}

fn subject(actor: VerifiedActor, permission: Permission) -> String {
    use std::fmt::Write;

    let mut subject = String::from("siphon/v1/");
    for byte in actor.scope_id.0 {
        write!(subject, "{byte:02x}").expect("writing to a String");
    }
    subject.push('/');
    for byte in actor.device_id.0 {
        write!(subject, "{byte:02x}").expect("writing to a String");
    }
    let permission = match permission {
        Permission::Read => 'r',
        Permission::Write => 'w',
        Permission::Admin => 'a',
        Permission::AcquireLease => 'l',
    };
    subject.push('/');
    subject.push(permission);
    subject
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
impl<P> CapabilityGuard for CapabilityBridge<P>
where
    P: Fn(VerifiedActor) -> Option<CapabilityPolicy> + Send + Sync + 'static,
{
    fn check(&self, endpoint: &EndpointDescriptor, ctx: &AuthContext) -> CapabilityDecision {
        let Some((actor, can_write)) = ctx.subject.as_deref().and_then(parse_subject) else {
            return CapabilityDecision::Deny {
                reason: "unverified scope identity".into(),
            };
        };
        let Some(policy) = self.policy(actor) else {
            return CapabilityDecision::Deny {
                reason: "scope policy does not authorize this identity".into(),
            };
        };
        if !can_write
            && (endpoint.kind == EndpointKind::Action
                || endpoint.effect_level != EffectLevel::ReadOnly)
        {
            return CapabilityDecision::Deny {
                reason: "request does not carry write authorization".into(),
            };
        }
        let current = AuthContext {
            subject: ctx.subject.clone(),
            actor: policy.actor,
            scopes: ctx
                .scopes
                .iter()
                .filter(|scope| policy.scopes.contains(scope))
                .cloned()
                .collect(),
        };
        DefaultCapabilityGuard.check(endpoint, &current)
    }
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
fn parse_subject(subject: &str) -> Option<(VerifiedActor, bool)> {
    let rest = subject.strip_prefix("siphon/v1/")?;
    let (scope, rest) = rest.split_once('/')?;
    let (device, permission) = rest.split_once('/')?;
    let can_write = match permission {
        "w" => true,
        "r" | "a" | "l" => false,
        _ => return None,
    };
    Some((
        VerifiedActor {
            scope_id: ScopeId(decode_hex(scope)?),
            device_id: DeviceId(decode_hex(device)?),
        },
        can_write,
    ))
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
fn decode_hex<const N: usize>(encoded: &str) -> Option<[u8; N]> {
    let (pairs, remainder) = encoded.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() || pairs.len() != N {
        return None;
    }
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }
    let mut decoded = [0; N];
    for (out, &[hi, lo]) in decoded.iter_mut().zip(pairs) {
        *out = nibble(hi)? << 4 | nibble(lo)?;
    }
    Some(decoded)
}

#[cfg(all(test, feature = "native", not(target_arch = "wasm32")))]
mod tests {
    use ed25519_dalek::SigningKey;
    use octoii_e2ee::StaticMembership;

    use super::*;

    #[test]
    fn signed_read_context_cannot_be_repurposed_for_an_effectful_action() {
        let key = SigningKey::from_bytes(&[17; 32]);
        let actor = VerifiedActor {
            scope_id: ScopeId([23; 16]),
            device_id: DeviceId(key.verifying_key().to_bytes()),
        };
        let mut verifier = StaticMembership::default();
        verifier.set_permissions(
            actor.scope_id,
            actor.device_id,
            [Permission::Read, Permission::Write],
        );
        let mut replay = RequestReplayGuard::new(10, 8);
        let bridge = CapabilityBridge::new(move |candidate| {
            (candidate == actor)
                .then(|| CapabilityPolicy::new(ActorKind::Agent, vec!["edit".into()]))
        });

        let mut request = SignedRequest {
            version: SignedRequest::VERSION,
            scope_id: actor.scope_id,
            key_epoch: 0,
            auth_ref: None,
            action: 1,
            timestamp_ms: 10,
            nonce: [1; 16],
            payload_digest: [18; 32],
            writer: actor.device_id,
            signature: [0; 64],
        };
        let mut expected = RequestContext {
            scope_id: actor.scope_id,
            required: Permission::Read,
            action: 1,
            payload_digest: request.payload_digest,
        };
        request.sign(&key).unwrap();
        let read = bridge
            .bind_request(&mut replay, &verifier, &request, &expected, 10)
            .unwrap();
        let action = EndpointDescriptor {
            kind: EndpointKind::Action,
            path: "/edit".into(),
            name: "edit".into(),
            description: String::new(),
            effect_level: EffectLevel::RequiresApproval,
            required_scopes: vec!["edit".into()],
            input_schema: None,
            output_schema: None,
        };
        assert!(matches!(
            bridge.check(&action, &read),
            CapabilityDecision::Deny { .. }
        ));

        expected.required = Permission::Write;
        request.nonce = [2; 16];
        request.sign(&key).unwrap();
        let mut write = bridge
            .bind_request(&mut replay, &verifier, &request, &expected, 10)
            .unwrap();
        // The execution policy, rather than a presentation-layer actor label,
        // decides whether human approval is required.
        write.actor = ActorKind::Human;
        assert!(matches!(
            bridge.check(&action, &write),
            CapabilityDecision::RequireApproval { .. }
        ));
    }
}
