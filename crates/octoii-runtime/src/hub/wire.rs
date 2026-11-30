use bytes::Bytes;
use serde::{Deserialize, Serialize};
use siphon_hub::{ChunkResponse, HubError, HubOperation, HubResponse, ReachabilityDigest};
use siphon_store::{
    CasOutcome, ChunkId, DeviceId, DeviceRoster, Durability, RefHash, SignedRefHead, SignedRequest,
    StoreError,
};

pub const MAX_HUB_MESSAGE: usize = 34 * 1024 * 1024;
pub const AUDIENCE_REQUEST: &[u8] = &[0];
const VERSION: u8 = 2;

type Result<T> = std::result::Result<T, StoreError>;

pub struct HubRequest {
    pub request: SignedRequest,
    operation: Operation,
}

pub enum HubRequestOperation<'a> {
    Relay(HubOperation<'a>),
    Reachability(&'a [u8]),
}

impl HubRequest {
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let (envelope, operation) = decode::<(Vec<u8>, WireOperation)>(bytes)?;
        Ok(Self {
            request: SignedRequest::decode(&envelope)?,
            operation: operation.try_into()?,
        })
    }

    pub fn operation(&self) -> HubRequestOperation<'_> {
        HubRequestOperation::Relay(match &self.operation {
            Operation::Head => HubOperation::Head,
            Operation::BranchHead(writer) => HubOperation::BranchHead { writer: *writer },
            Operation::Cas(expected, next, durability) => HubOperation::Cas {
                expected: *expected,
                next,
                durability: *durability,
            },
            Operation::BranchCas(expected, next, durability) => HubOperation::BranchCas {
                expected: *expected,
                next,
                durability: *durability,
            },
            Operation::GetChunks(ids) => HubOperation::GetChunks { ids },
            Operation::PutChunks(chunks, durability) => HubOperation::PutChunks {
                chunks,
                durability: *durability,
            },
            Operation::PublishRoster(roster) => HubOperation::PublishRoster { roster },
            Operation::Reachability(bytes) => return HubRequestOperation::Reachability(bytes),
        })
    }

    pub(super) fn encode_reachability(
        request: &SignedRequest,
        digest: &ReachabilityDigest,
    ) -> Result<Bytes> {
        encode(&(
            request.encode()?,
            WireOperation::Reachability(digest.encode()),
        ))
    }

    pub(super) fn encode(request: &SignedRequest, operation: HubOperation<'_>) -> Result<Bytes> {
        let operation = match operation {
            HubOperation::Head => WireOperation::Head,
            HubOperation::BranchHead { writer } => WireOperation::BranchHead(writer.0),
            HubOperation::Cas {
                expected,
                next,
                durability,
            } => WireOperation::Cas(
                expected.map(|hash| hash.0),
                next.encode()?,
                durability.into(),
            ),
            HubOperation::BranchCas {
                expected,
                next,
                durability,
            } => WireOperation::BranchCas(
                expected.map(|hash| hash.0),
                next.encode()?,
                durability.into(),
            ),
            HubOperation::GetChunks { ids } => {
                WireOperation::GetChunks(ids.iter().map(|id| id.0).collect())
            }
            HubOperation::PutChunks { chunks, durability } => WireOperation::PutChunks(
                chunks
                    .iter()
                    .map(|(id, bytes)| (id.0, bytes.clone()))
                    .collect(),
                durability.into(),
            ),
            HubOperation::PublishRoster { roster } => {
                WireOperation::PublishRoster(roster.encode()?)
            }
        };
        encode(&(request.encode()?, operation))
    }
}

enum Operation {
    Head,
    BranchHead(DeviceId),
    Cas(Option<RefHash>, SignedRefHead, Durability),
    BranchCas(Option<RefHash>, SignedRefHead, Durability),
    GetChunks(Vec<ChunkId>),
    PutChunks(Vec<(ChunkId, Bytes)>, Durability),
    PublishRoster(DeviceRoster),
    Reachability(Vec<u8>),
}

#[derive(Deserialize, Serialize)]
enum WireOperation {
    Head,
    BranchHead([u8; 32]),
    Cas(Option<[u8; 32]>, Vec<u8>, WireDurability),
    BranchCas(Option<[u8; 32]>, Vec<u8>, WireDurability),
    GetChunks(Vec<[u8; 32]>),
    PutChunks(Vec<([u8; 32], Bytes)>, WireDurability),
    PublishRoster(Vec<u8>),
    Reachability(Vec<u8>),
}

impl TryFrom<WireOperation> for Operation {
    type Error = StoreError;

    fn try_from(operation: WireOperation) -> Result<Self> {
        Ok(match operation {
            WireOperation::Head => Operation::Head,
            WireOperation::BranchHead(writer) => Operation::BranchHead(DeviceId(writer)),
            WireOperation::Cas(expected, next, durability) => Operation::Cas(
                expected.map(RefHash),
                SignedRefHead::decode(&next)?,
                durability.into(),
            ),
            WireOperation::BranchCas(expected, next, durability) => Operation::BranchCas(
                expected.map(RefHash),
                SignedRefHead::decode(&next)?,
                durability.into(),
            ),
            WireOperation::GetChunks(ids) => {
                Operation::GetChunks(ids.into_iter().map(ChunkId).collect())
            }
            WireOperation::PutChunks(chunks, durability) => Operation::PutChunks(
                chunks
                    .into_iter()
                    .map(|(id, bytes)| (ChunkId(id), bytes))
                    .collect(),
                durability.into(),
            ),
            WireOperation::PublishRoster(roster) => {
                Operation::PublishRoster(DeviceRoster::decode(&roster)?)
            }
            WireOperation::Reachability(bytes) => Operation::Reachability(bytes),
        })
    }
}

#[derive(Deserialize, Serialize)]
enum WireDurability {
    Buffered,
    Barrier,
    FullSync,
}

impl From<Durability> for WireDurability {
    fn from(value: Durability) -> Self {
        match value {
            Durability::Buffered => Self::Buffered,
            Durability::Barrier => Self::Barrier,
            Durability::FullSync => Self::FullSync,
        }
    }
}

impl From<WireDurability> for Durability {
    fn from(value: WireDurability) -> Self {
        match value {
            WireDurability::Buffered => Self::Buffered,
            WireDurability::Barrier => Self::Barrier,
            WireDurability::FullSync => Self::FullSync,
        }
    }
}

pub struct HubReply;

impl HubReply {
    pub fn encode(nonce: [u8; 16], response: siphon_hub::Result<HubResponse>) -> Result<Bytes> {
        let response = match response {
            Ok(HubResponse::Head(head)) => WireReply::Head(encode_head(head)?),
            Ok(HubResponse::Cas(CasOutcome::Committed(hash))) => WireReply::Committed(hash.0),
            Ok(HubResponse::Cas(CasOutcome::Conflict { current })) => {
                WireReply::Conflict(encode_head(current)?)
            }
            Ok(HubResponse::Chunks(chunks)) => WireReply::Chunks(chunks.chunks),
            Ok(HubResponse::Stored) => WireReply::Stored,
            Ok(HubResponse::Roster(id)) => WireReply::Roster(id.0),
            Err(error) => match error.encode_recovery() {
                Some(recovery) => WireReply::Recovery(recovery),
                None => WireReply::Error(StoreError::from(error).into()),
            },
        };
        encode(&(nonce, response))
    }

    pub(super) fn decode(bytes: &[u8], nonce: [u8; 16]) -> siphon_hub::Result<HubResponse> {
        let (echo, response) = decode::<([u8; 16], WireReply)>(bytes)?;
        if echo != nonce {
            return Err(StoreError::IntegrityMismatch.into());
        }
        Ok(match response {
            WireReply::Head(head) => HubResponse::Head(decode_head(head)?),
            WireReply::Committed(hash) => HubResponse::Cas(CasOutcome::Committed(RefHash(hash))),
            WireReply::Conflict(head) => HubResponse::Cas(CasOutcome::Conflict {
                current: decode_head(head)?,
            }),
            WireReply::Chunks(chunks) => HubResponse::Chunks(ChunkResponse {
                chunks,
                cache_control: "no-store",
            }),
            WireReply::Stored => HubResponse::Stored,
            WireReply::Roster(id) => HubResponse::Roster(ChunkId(id)),
            WireReply::Error(error) => return Err(StoreError::from(error).into()),
            WireReply::Recovery(recovery) => return Err(HubError::decode_recovery(&recovery)?),
        })
    }
}

#[derive(Deserialize, Serialize)]
enum WireReply {
    Head(Option<Vec<u8>>),
    Committed([u8; 32]),
    Conflict(Option<Vec<u8>>),
    Chunks(Vec<Option<Bytes>>),
    Stored,
    Roster([u8; 32]),
    Error(WireError),
    Recovery(Bytes),
}

#[derive(Deserialize, Serialize)]
enum WireError {
    Unauthorized,
    Rollback,
    Integrity,
    MissingChunk([u8; 32]),
    TooLarge,
    ReadOnly,
    Invalid,
    Internal,
}

impl From<StoreError> for WireError {
    fn from(value: StoreError) -> Self {
        match value {
            StoreError::Unauthorized | StoreError::Auth(_) => Self::Unauthorized,
            StoreError::RollbackAttack => Self::Rollback,
            StoreError::IntegrityMismatch => Self::Integrity,
            StoreError::MissingChunk(id) => Self::MissingChunk(id.0),
            StoreError::Overflow => Self::TooLarge,
            StoreError::ReadOnly => Self::ReadOnly,
            StoreError::InvalidFormat(_) => Self::Invalid,
            error => {
                tracing::warn!(%error, "hub request failed");
                Self::Internal
            }
        }
    }
}

impl From<WireError> for StoreError {
    fn from(value: WireError) -> Self {
        match value {
            WireError::Unauthorized => Self::Unauthorized,
            WireError::Rollback => Self::RollbackAttack,
            WireError::Integrity => Self::IntegrityMismatch,
            WireError::MissingChunk(id) => Self::MissingChunk(ChunkId(id)),
            WireError::TooLarge => Self::Overflow,
            WireError::ReadOnly => Self::ReadOnly,
            WireError::Invalid => Self::InvalidFormat("invalid hub request"),
            WireError::Internal => std::io::Error::other("hub request failed").into(),
        }
    }
}

fn encode_head(head: Option<SignedRefHead>) -> Result<Option<Vec<u8>>> {
    Ok(head.map(|head| head.encode()).transpose()?)
}

fn decode_head(bytes: Option<Vec<u8>>) -> Result<Option<SignedRefHead>> {
    Ok(bytes.as_deref().map(SignedRefHead::decode).transpose()?)
}

fn encode(value: &impl Serialize) -> Result<Bytes> {
    let bytes = postcard::to_extend(value, vec![VERSION])
        .map_err(|_| StoreError::InvalidFormat("invalid hub message"))?;
    check_size(bytes.len())?;
    Ok(bytes.into())
}

fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    check_size(bytes.len())?;
    let Some((&VERSION, bytes)) = bytes.split_first() else {
        return Err(StoreError::InvalidFormat("invalid hub message version"));
    };
    let (decoded, remainder) = postcard::take_from_bytes(bytes)
        .map_err(|_| StoreError::InvalidFormat("invalid hub message"))?;
    if !remainder.is_empty() {
        return Err(StoreError::InvalidFormat(
            "unexpected bytes after hub message",
        ));
    }
    Ok(decoded)
}

pub(super) fn check_size(len: usize) -> Result<()> {
    if len > MAX_HUB_MESSAGE {
        return Err(StoreError::Overflow);
    }
    Ok(())
}
