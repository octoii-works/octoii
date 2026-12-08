//! The signed enrollment exchange travels between local operators as tokens.

use std::{collections::BTreeMap, io};

use crate::peer_mesh::transport::grants::ExecPeerGrant;
use ed25519_dalek::{Signature, Signer, SigningKey};
use octoii_e2ee::XWingPublicKey;
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use {
    octoii_core::{HostContact, HostId},
    octoii_protocol::peer::{PeerReply, PeerStep},
};

pub(crate) const TTL_MS: u64 = 5 * 60 * 1000;
const MAX_PENDING: usize = 32;
const MAX_TOKEN_BYTES: usize = 32 * 1024;
const SIGNING_DOMAIN: &[u8] = b"octoii/v1/peer-enrollment\0";

type Digest = [u8; 32];

#[derive(Clone, Serialize, Deserialize)]
struct Participant {
    host: HostId,
    agreement_key: Vec<u8>,
    contact: Vec<u8>,
}

impl Participant {
    fn new(host: HostId, key: &XWingPublicKey, contact: HostContact) -> io::Result<Self> {
        if contact.host_id != host {
            return Err(invalid());
        }
        Ok(Self {
            host,
            agreement_key: key.as_bytes().to_vec(),
            contact: contact.encode().map_err(io::Error::other)?,
        })
    }

    fn validate(&self) -> io::Result<(XWingPublicKey, HostContact)> {
        let key = XWingPublicKey::decode(&self.agreement_key).map_err(io::Error::other)?;
        let contact = HostContact::decode(&self.contact).map_err(io::Error::other)?;
        if contact.host_id != self.host {
            return Err(invalid());
        }
        Ok((key, contact))
    }
}

#[derive(Serialize, Deserialize)]
enum Message {
    Invite {
        issuer: HostId,
        expires_ms: u64,
        commitment: Digest,
    },
    Response {
        invite: Digest,
        joiner: Participant,
        nonce: Digest,
    },
    Challenge {
        invite: Digest,
        response: Digest,
        issuer: Participant,
        nonce: Digest,
    },
    Confirmation {
        invite: Digest,
        challenge: Digest,
        joiner: HostId,
    },
    Receipt {
        invite: Digest,
        confirmation: Digest,
        issuer: HostId,
    },
}

impl Message {
    fn signer(&self) -> HostId {
        match self {
            Self::Invite { issuer, .. } | Self::Receipt { issuer, .. } => *issuer,
            Self::Response { joiner, .. } => joiner.host,
            Self::Challenge { issuer, .. } => issuer.host,
            Self::Confirmation { joiner, .. } => *joiner,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Signed {
    message: Message,
    signature: Vec<u8>,
}

impl Signed {
    fn sign(message: Message, signer: &SigningKey) -> io::Result<Self> {
        let signature = signer.sign(&signing_wire(&message)?).to_bytes().to_vec();
        Ok(Self { message, signature })
    }

    fn encode(&self) -> io::Result<String> {
        Ok(hex::encode(
            postcard::to_stdvec(self).map_err(io::Error::other)?,
        ))
    }

    fn decode(token: &str) -> io::Result<Self> {
        if token.is_empty() || token.len() > MAX_TOKEN_BYTES * 2 {
            return Err(invalid());
        }
        let bytes = hex::decode(token).map_err(|_| invalid())?;
        let (signed, rest) = postcard::take_from_bytes::<Self>(&bytes).map_err(|_| invalid())?;
        if !rest.is_empty() {
            return Err(invalid());
        }
        let key = signed
            .message
            .signer()
            .verifying_key()
            .map_err(|_| invalid())?;
        let signature = Signature::from_slice(&signed.signature).map_err(|_| invalid())?;
        key.verify_strict(&signing_wire(&signed.message)?, &signature)
            .map_err(|_| invalid())?;
        Ok(signed)
    }

    fn digest(&self) -> io::Result<Digest> {
        let bytes = postcard::to_stdvec(self).map_err(io::Error::other)?;
        Ok(*blake3::hash(&bytes).as_bytes())
    }
}

fn signing_wire(message: &Message) -> io::Result<Vec<u8>> {
    let mut wire = SIGNING_DOMAIN.to_vec();
    wire.extend(postcard::to_stdvec(message).map_err(io::Error::other)?);
    Ok(wire)
}

pub(crate) fn is_invite(token: &str) -> io::Result<bool> {
    Ok(matches!(
        Signed::decode(token)?.message,
        Message::Invite { .. }
    ))
}

pub(crate) fn invite_deadline(token: &str) -> io::Result<u64> {
    match Signed::decode(token)?.message {
        Message::Invite { expires_ms, .. } => Ok(expires_ms),
        _ => Err(invalid()),
    }
}

pub(crate) fn describe_token(token: &str) -> io::Result<(HostId, &'static str)> {
    let message = Signed::decode(token)?.message;
    let stage = match message {
        Message::Invite { .. } => "Respond to enrollment invitation from",
        Message::Response { .. } => "Issue enrollment challenge to",
        Message::Challenge { .. } => "Review or confirm enrollment challenge from",
        Message::Confirmation { .. } => "Review or approve enrollment of",
        Message::Receipt { .. } => "Finish enrollment of",
    };
    Ok((message.signer(), stage))
}

pub(crate) struct Enrollment {
    pub(crate) peer: HostId,
    pub(crate) key: XWingPublicKey,
    pub(crate) contact: HostContact,
    pub(crate) grants: Vec<ExecPeerGrant>,
}

pub(crate) struct Exchange {
    pub(crate) reply: PeerReply,
    pub(crate) enrollment: Option<Enrollment>,
    pub(crate) expires_at_ms: u64,
}

pub(crate) struct Pairing {
    signer: SigningKey,
    agreement_key: XWingPublicKey,
    offers: BTreeMap<Digest, Offer>,
    joins: BTreeMap<Digest, Join>,
}

struct Offer {
    expires_ms: u64,
    issuer: Participant,
    nonce: Digest,
    grants: Vec<ExecPeerGrant>,
    challenge: Option<OfferChallenge>,
}

struct OfferChallenge {
    joiner: Participant,
    digest: Digest,
    sas: String,
}

struct Join {
    expires_ms: u64,
    issuer: HostId,
    commitment: Digest,
    response: Digest,
    grants: Vec<ExecPeerGrant>,
    confirmed: Option<JoinConfirmation>,
}

struct JoinConfirmation {
    issuer: Participant,
    digest: Digest,
}

impl Pairing {
    pub(crate) fn new(signer: SigningKey, agreement_key: XWingPublicKey) -> Self {
        Self {
            signer,
            agreement_key,
            offers: BTreeMap::new(),
            joins: BTreeMap::new(),
        }
    }

    pub(crate) fn host(&self) -> HostId {
        HostId::from_verifying_key(&self.signer.verifying_key())
    }

    pub(crate) fn invalidate(&mut self, host: HostId) {
        // An unclaimed invitation has no identity to compare against.
        self.offers.retain(|_, offer| {
            offer
                .challenge
                .as_ref()
                .is_some_and(|challenge| challenge.joiner.host != host)
        });
        self.joins.retain(|_, join| join.issuer != host);
    }

    fn purge(&mut self, now_ms: u64) {
        self.offers.retain(|_, offer| offer.expires_ms > now_ms);
        self.joins.retain(|_, join| join.expires_ms > now_ms);
    }

    pub(crate) fn invite(
        &mut self,
        contact: HostContact,
        grants: Vec<ExecPeerGrant>,
        now_ms: u64,
    ) -> io::Result<PeerReply> {
        self.purge(now_ms);
        if self.offers.len() >= MAX_PENDING {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "too many outstanding peer invites",
            ));
        }
        let host = self.host();
        let issuer = Participant::new(host, &self.agreement_key, contact)?;
        let nonce = random_nonce();
        let expires_ms = now_ms.checked_add(TTL_MS).ok_or_else(invalid)?;
        let invite = Signed::sign(
            Message::Invite {
                issuer: host,
                expires_ms,
                commitment: commitment(&issuer, &nonce)?,
            },
            &self.signer,
        )?;
        let digest = invite.digest()?;
        let token = invite.encode()?;
        self.offers.insert(
            digest,
            Offer {
                expires_ms,
                issuer,
                nonce,
                grants,
                challenge: None,
            },
        );
        Ok(reply(PeerStep::ShareInvite, None, Some(token), None))
    }

    pub(crate) fn join(
        &mut self,
        token: &str,
        supplied_sas: Option<&str>,
        local_contact: Option<HostContact>,
        grants: Vec<ExecPeerGrant>,
        now_ms: u64,
    ) -> io::Result<Exchange> {
        self.purge(now_ms);
        let signed = Signed::decode(token)?;
        let digest = signed.digest()?;
        if signed.message.signer() == self.host() {
            return Err(invalid());
        }
        if !matches!(signed.message, Message::Invite { .. })
            && (!grants.is_empty() || local_contact.is_some())
        {
            return Err(invalid());
        }
        match signed.message {
            Message::Invite {
                issuer,
                expires_ms,
                commitment,
            } => {
                if supplied_sas.is_some()
                    || self.joins.len() >= MAX_PENDING
                    || self.joins.contains_key(&digest)
                    || expires_ms <= now_ms
                    || expires_ms.saturating_sub(now_ms) > TTL_MS
                {
                    return Err(invalid());
                }
                let joiner = Participant::new(
                    self.host(),
                    &self.agreement_key,
                    local_contact.ok_or_else(invalid)?,
                )?;
                let response = Signed::sign(
                    Message::Response {
                        invite: digest,
                        joiner,
                        nonce: random_nonce(),
                    },
                    &self.signer,
                )?;
                let token = response.encode()?;
                self.joins.insert(
                    digest,
                    Join {
                        expires_ms,
                        issuer,
                        commitment,
                        response: response.digest()?,
                        grants,
                        confirmed: None,
                    },
                );
                Ok(exchange(
                    PeerStep::ShareResponse,
                    issuer,
                    Some(token),
                    None,
                    expires_ms,
                ))
            }
            Message::Response { invite, joiner, .. } => {
                let offer = self.offers.get_mut(&invite).ok_or_else(invalid)?;
                if supplied_sas.is_some() || offer.challenge.is_some() {
                    return Err(invalid());
                }
                joiner.validate()?;
                let challenge = Signed::sign(
                    Message::Challenge {
                        invite,
                        response: digest,
                        issuer: offer.issuer.clone(),
                        nonce: offer.nonce,
                    },
                    &self.signer,
                )?;
                let challenge_digest = challenge.digest()?;
                let sas = short_authentication_string(&invite, &digest, &challenge_digest);
                let token = challenge.encode()?;
                let host = joiner.host;
                offer.challenge = Some(OfferChallenge {
                    joiner,
                    digest: challenge_digest,
                    sas: sas.clone(),
                });
                Ok(exchange(
                    PeerStep::ShareChallenge,
                    host,
                    Some(token),
                    Some(sas),
                    offer.expires_ms,
                ))
            }
            Message::Challenge {
                invite,
                response,
                issuer,
                nonce,
            } => {
                let host = self.host();
                let join = self.joins.get_mut(&invite).ok_or_else(invalid)?;
                if join.issuer != issuer.host
                    || join.response != response
                    || join.confirmed.is_some()
                    || commitment(&issuer, &nonce)? != join.commitment
                {
                    return Err(invalid());
                }
                issuer.validate()?;
                let sas = short_authentication_string(&invite, &response, &digest);
                if supplied_sas.is_none() {
                    return Ok(exchange(
                        PeerStep::ConfirmChallenge,
                        issuer.host,
                        None,
                        Some(sas),
                        join.expires_ms,
                    ));
                }
                verify_sas(supplied_sas, &sas)?;
                let confirmation = Signed::sign(
                    Message::Confirmation {
                        invite,
                        challenge: digest,
                        joiner: host,
                    },
                    &self.signer,
                )?;
                let token = confirmation.encode()?;
                let host = issuer.host;
                join.confirmed = Some(JoinConfirmation {
                    issuer,
                    digest: confirmation.digest()?,
                });
                Ok(exchange(
                    PeerStep::ShareConfirmation,
                    host,
                    Some(token),
                    None,
                    join.expires_ms,
                ))
            }
            Message::Confirmation {
                invite,
                challenge,
                joiner,
            } => {
                let offer = self.offers.get(&invite).ok_or_else(invalid)?;
                let bound = offer.challenge.as_ref().ok_or_else(invalid)?;
                if bound.digest != challenge || bound.joiner.host != joiner {
                    return Err(invalid());
                }
                if supplied_sas.is_none() {
                    return Ok(exchange(
                        PeerStep::ConfirmPeer,
                        joiner,
                        None,
                        Some(bound.sas.clone()),
                        offer.expires_ms,
                    ));
                }
                verify_sas(supplied_sas, &bound.sas)?;
                let (key, contact) = bound.joiner.validate()?;
                let receipt = Signed::sign(
                    Message::Receipt {
                        invite,
                        confirmation: digest,
                        issuer: self.host(),
                    },
                    &self.signer,
                )?;
                let token = receipt.encode()?;
                let offer = self.offers.remove(&invite).expect("checked invitation");
                Ok(Exchange {
                    reply: reply(PeerStep::ShareReceipt, Some(joiner), Some(token), None),
                    expires_at_ms: offer.expires_ms,
                    enrollment: Some(Enrollment {
                        peer: joiner,
                        key,
                        contact,
                        grants: offer.grants,
                    }),
                })
            }
            Message::Receipt {
                invite,
                confirmation,
                issuer,
            } => {
                let pending = self.joins.get(&invite).ok_or_else(invalid)?;
                let confirmed = pending.confirmed.as_ref().ok_or_else(invalid)?;
                if supplied_sas.is_some()
                    || pending.issuer != issuer
                    || confirmed.digest != confirmation
                {
                    return Err(invalid());
                }
                let (key, contact) = confirmed.issuer.validate()?;
                let pending = self.joins.remove(&invite).expect("checked join");
                Ok(Exchange {
                    reply: reply(PeerStep::Enrolled, Some(issuer), None, None),
                    expires_at_ms: pending.expires_ms,
                    enrollment: Some(Enrollment {
                        peer: issuer,
                        key,
                        contact,
                        grants: pending.grants,
                    }),
                })
            }
        }
    }
}

fn random_nonce() -> Digest {
    let mut nonce = [0; 32];
    OsRng.fill_bytes(&mut nonce);
    nonce
}

fn commitment(issuer: &Participant, nonce: &Digest) -> io::Result<Digest> {
    let mut hash = blake3::Hasher::new_derive_key("octoii/v1/peer-invite-commitment");
    hash.update(nonce);
    hash.update(&postcard::to_stdvec(issuer).map_err(io::Error::other)?);
    Ok(*hash.finalize().as_bytes())
}

fn short_authentication_string(invite: &Digest, response: &Digest, challenge: &Digest) -> String {
    let mut hash = blake3::Hasher::new_derive_key("octoii/v1/peer-enrollment-sas");
    hash.update(invite);
    hash.update(response);
    hash.update(challenge);
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&hash.finalize().as_bytes()[..8]);
    format!("{:06}", u64::from_be_bytes(bytes) % 1_000_000)
}

fn verify_sas(supplied: Option<&str>, expected: &str) -> io::Result<()> {
    if supplied
        .is_some_and(|sas| sas.len() == 6 && bool::from(sas.as_bytes().ct_eq(expected.as_bytes())))
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "peer authentication code does not match",
        ))
    }
}

fn reply(
    step: PeerStep,
    peer: Option<HostId>,
    token: Option<String>,
    sas: Option<String>,
) -> PeerReply {
    PeerReply::Exchange {
        step,
        peer,
        token,
        sas,
    }
}

fn exchange(
    step: PeerStep,
    peer: HostId,
    token: Option<String>,
    sas: Option<String>,
    expires_at_ms: u64,
) -> Exchange {
    Exchange {
        reply: reply(step, Some(peer), token, sas),
        enrollment: None,
        expires_at_ms,
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid, expired, or already used peer token",
    )
}

#[cfg(test)]
mod tests {
    use octoii_core::{AccessMode, EndpointCandidate, HostProfile, WorkspaceId};
    use octoii_e2ee::XWingSecretKey;

    use super::*;

    fn daemon(seed: u8) -> (Pairing, HostContact) {
        let signer = SigningKey::from_bytes(&[seed; 32]);
        let host_id = HostId::from_verifying_key(&signer.verifying_key());
        let contact = HostContact::sign(
            HostProfile {
                host_id,
                name: format!("host-{seed}"),
                os: "macos".into(),
                arch: "aarch64".into(),
                tags: vec![],
                repos: vec![],
                online: true,
                updated_at_ms: 0,
                ceiling: AccessMode::Ask,
            },
            vec![EndpointCandidate::direct("127.0.0.1:4000".parse().unwrap())],
            None,
            false,
            1,
            &signer,
        )
        .unwrap();
        let key = XWingSecretKey::from_seed(&[seed; 32]).unwrap().public_key();
        (Pairing::new(signer, key), contact)
    }

    fn packet(reply: PeerReply, expected: PeerStep) -> (Option<String>, Option<String>) {
        let PeerReply::Exchange {
            step, token, sas, ..
        } = reply
        else {
            panic!("expected a token");
        };
        assert_eq!(step, expected);
        (token, sas)
    }

    #[test]
    fn both_hosts_confirm_the_same_committed_transcript_once() {
        let (mut issuer, issuer_contact) = daemon(1);
        let (mut joiner, joiner_contact) = daemon(2);
        let grant = ExecPeerGrant {
            workspace: WorkspaceId([3; 16]),
            generation: 8,
            ceiling: AccessMode::Auto,
        };
        let (invite, _) = packet(
            issuer.invite(issuer_contact, vec![grant], 1).unwrap(),
            PeerStep::ShareInvite,
        );
        let invite = invite.unwrap();
        assert!(invite.len() < 512);
        let response = joiner
            .join(&invite, None, Some(joiner_contact), vec![], 2)
            .unwrap();
        assert!(response.enrollment.is_none());
        let (response, _) = packet(response.reply, PeerStep::ShareResponse);
        let response = response.unwrap();
        let challenge = issuer.join(&response, None, None, vec![], 3).unwrap();
        assert!(challenge.enrollment.is_none());
        let (challenge, sas) = packet(challenge.reply, PeerStep::ShareChallenge);
        let challenge = challenge.unwrap();
        let sas = sas.unwrap();
        assert_eq!(sas.len(), 6);
        assert!(issuer.join(&response, None, None, vec![], 3).is_err());
        let review = joiner.join(&challenge, None, None, vec![], 4).unwrap();
        let (_, compared) = packet(review.reply, PeerStep::ConfirmChallenge);
        assert_eq!(compared.as_deref(), Some(sas.as_str()));
        let changed = if sas == "000000" { "000001" } else { "000000" };
        assert!(
            joiner
                .join(&challenge, Some(changed), None, vec![], 5)
                .is_err()
        );
        let confirmation = joiner
            .join(&challenge, Some(&sas), None, vec![], 5)
            .unwrap();
        assert!(confirmation.enrollment.is_none());
        let (confirmation, _) = packet(confirmation.reply, PeerStep::ShareConfirmation);
        let confirmation = confirmation.unwrap();
        let review = issuer.join(&confirmation, None, None, vec![], 6).unwrap();
        assert!(review.enrollment.is_none());
        let (_, compared) = packet(review.reply, PeerStep::ConfirmPeer);
        assert_eq!(compared.as_deref(), Some(sas.as_str()));
        let receipt = issuer
            .join(&confirmation, Some(&sas), None, vec![], 7)
            .unwrap();
        let admitted = receipt.enrollment.unwrap();
        assert_eq!(admitted.peer, joiner.host());
        assert_eq!(admitted.grants, [grant]);
        assert_eq!(admitted.contact.host_id, joiner.host());
        assert!(
            issuer
                .join(&confirmation, Some(&sas), None, vec![], 9)
                .is_err()
        );
        let (receipt, _) = packet(receipt.reply, PeerStep::ShareReceipt);
        let receipt = receipt.unwrap();
        let enrolled = joiner.join(&receipt, None, None, vec![], 8).unwrap();
        assert_eq!(enrolled.enrollment.unwrap().peer, issuer.host());
        packet(enrolled.reply, PeerStep::Enrolled);
        assert!(joiner.join(&receipt, None, None, vec![], 9).is_err());
    }

    #[test]
    fn signature_expiry_and_issuer_state_are_required() {
        let (mut issuer, contact) = daemon(4);
        let (mut joiner, joining) = daemon(5);
        let (token, _) = packet(
            issuer.invite(contact, vec![], 10).unwrap(),
            PeerStep::ShareInvite,
        );
        let token = token.unwrap();
        let mut tampered = hex::decode(&token).unwrap();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(
            joiner
                .join(
                    &hex::encode(tampered),
                    None,
                    Some(joining.clone()),
                    vec![],
                    11
                )
                .is_err()
        );
        assert!(
            joiner
                .join(&token, None, Some(joining.clone()), vec![], 10 + TTL_MS)
                .is_err()
        );
        let response = joiner
            .join(&token, None, Some(joining), vec![], 11)
            .unwrap();
        let (response, _) = packet(response.reply, PeerStep::ShareResponse);
        let (mut restarted, _) = daemon(4);
        assert!(
            restarted
                .join(&response.unwrap(), None, None, vec![], 12)
                .is_err()
        );
    }
}
