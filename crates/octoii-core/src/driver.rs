//! Durable driver and external provider session identities.

use std::{collections::HashSet, num::NonZeroU64};

use serde::{Deserialize, Serialize};
use siphon_store::{DeviceId, ScopeId};

use crate::schema::{device_id, scope_id};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    OctoiiNative,
    #[serde(untagged)]
    External(HarnessDriverKind),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessDriverKind {
    Acp,
    Codex,
    Claude,
}

impl HarnessDriverKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acp => "acp",
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessInstanceRef {
    pub driver: HarnessDriverKind,
    #[serde(with = "device_id")]
    pub host: DeviceId,
    pub instance_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DriverBinding {
    OctoiiNative,
    External {
        instance: HarnessInstanceRef,
        state: ExternalBindingState,
    },
}

impl DriverBinding {
    pub fn kind(&self) -> DriverKind {
        match self {
            Self::OctoiiNative => DriverKind::OctoiiNative,
            Self::External { instance, .. } => DriverKind::External(instance.driver),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalBindingState {
    Ready,
    NeedsHandoff { reason: HandoffReason },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffReason {
    WorkspaceRelocated,
    ProfileChanged,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationIdentity {
    pub instance: HarnessInstanceRef,
    pub provider_handle: String,
}

impl ContinuationIdentity {
    fn validate(&self) -> Result<(), ProviderHandleError> {
        if self.provider_handle.trim().is_empty() || self.instance.instance_id.trim().is_empty() {
            return Err(ProviderHandleError::MissingIdentity);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderHandleRef {
    #[serde(with = "scope_id")]
    pub thread_scope: ScopeId,
    pub generation: NonZeroU64,
    pub identity: ContinuationIdentity,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderHandleLineage {
    Started,
    Replaced,
    Forked { source: ProviderHandleRef },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderHandleRecord {
    pub identity: ContinuationIdentity,
    pub lineage: ProviderHandleLineage,
}

/// The position in the chain is its one-based generation. A replacement
/// references the previous entry, while a fork names a source in another thread.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ProviderHandleChainRecord")]
pub struct ProviderHandleChain {
    #[serde(with = "scope_id")]
    thread_scope: ScopeId,
    records: Vec<ProviderHandleRecord>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderHandleChainRecord {
    #[serde(with = "scope_id")]
    thread_scope: ScopeId,
    records: Vec<ProviderHandleRecord>,
}

impl TryFrom<ProviderHandleChainRecord> for ProviderHandleChain {
    type Error = ProviderHandleError;

    fn try_from(record: ProviderHandleChainRecord) -> Result<Self, Self::Error> {
        let mut seen = HashSet::with_capacity(record.records.len());
        for (index, entry) in record.records.iter().enumerate() {
            entry
                .lineage
                .validate(record.thread_scope, index as u64, &entry.identity)?;
            if !seen.insert(&entry.identity) {
                return Err(ProviderHandleError::DuplicateIdentity);
            }
        }
        Ok(Self {
            thread_scope: record.thread_scope,
            records: record.records,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ProviderHandleError {
    #[error("provider handle chain advanced before this update")]
    StaleGeneration,
    #[error("provider handle and instance ID must be nonempty")]
    MissingIdentity,
    #[error("provider handle is already recorded in this chain")]
    DuplicateIdentity,
    #[error("provider handle lineage does not match its position")]
    InvalidLineage,
    #[error("a fork must use a new handle and originate in a distinct thread")]
    InvalidFork,
}

impl ProviderHandleLineage {
    fn validate(
        &self,
        thread_scope: ScopeId,
        generation: u64,
        identity: &ContinuationIdentity,
    ) -> Result<(), ProviderHandleError> {
        identity.validate()?;
        match self {
            Self::Started | Self::Forked { .. } if generation != 0 => {
                return Err(ProviderHandleError::InvalidLineage);
            }
            Self::Replaced if generation == 0 => {
                return Err(ProviderHandleError::InvalidLineage);
            }
            Self::Forked { source } => {
                source.identity.validate()?;
                if source.thread_scope == thread_scope || source.identity == *identity {
                    return Err(ProviderHandleError::InvalidFork);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl ProviderHandleChain {
    pub fn new(thread_scope: ScopeId) -> Self {
        Self {
            thread_scope,
            records: Vec::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.records.len() as u64
    }

    pub fn thread_scope(&self) -> ScopeId {
        self.thread_scope
    }

    pub fn records(&self) -> &[ProviderHandleRecord] {
        &self.records
    }

    pub fn head(&self) -> Option<ProviderHandleRef> {
        Some(ProviderHandleRef {
            thread_scope: self.thread_scope,
            generation: NonZeroU64::new(self.generation())?,
            identity: self.records.last()?.identity.clone(),
        })
    }

    pub fn append(
        &mut self,
        expected_generation: u64,
        identity: ContinuationIdentity,
        lineage: ProviderHandleLineage,
    ) -> Result<(), ProviderHandleError> {
        if self.generation() != expected_generation {
            return Err(ProviderHandleError::StaleGeneration);
        }
        lineage.validate(self.thread_scope, expected_generation, &identity)?;
        if self
            .records
            .iter()
            .any(|record| record.identity == identity)
        {
            return Err(ProviderHandleError::DuplicateIdentity);
        }
        self.records
            .push(ProviderHandleRecord { identity, lineage });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{decode, encode};

    fn identity(handle: &str) -> ContinuationIdentity {
        ContinuationIdentity {
            instance: HarnessInstanceRef {
                driver: HarnessDriverKind::Codex,
                host: DeviceId([1; 32]),
                instance_id: "work".into(),
            },
            provider_handle: handle.into(),
        }
    }

    #[test]
    fn replacement_retains_predecessor_and_rejects_stale_generations() {
        let mut chain = ProviderHandleChain::new(ScopeId([0; 16]));
        chain
            .append(0, identity("first"), ProviderHandleLineage::Started)
            .unwrap();
        let replacement = identity("replacement");
        assert_eq!(
            chain.append(0, replacement.clone(), ProviderHandleLineage::Replaced),
            Err(ProviderHandleError::StaleGeneration)
        );
        assert_eq!(
            chain.append(1, identity("first"), ProviderHandleLineage::Replaced),
            Err(ProviderHandleError::DuplicateIdentity)
        );
        chain
            .append(1, replacement, ProviderHandleLineage::Replaced)
            .unwrap();
        assert_eq!(chain.generation(), 2);
        assert_eq!(chain.records()[0].identity, identity("first"));
        assert_eq!(
            decode::<ProviderHandleChain>(&encode(&chain).unwrap()).unwrap(),
            chain
        );
    }

    #[test]
    fn forks_require_a_distinct_handle_and_thread() {
        let mut parent = ProviderHandleChain::new(ScopeId([0; 16]));
        parent
            .append(0, identity("parent"), ProviderHandleLineage::Started)
            .unwrap();
        let source = parent.head().unwrap();
        let mut child = ProviderHandleChain::new(ScopeId([1; 16]));
        let lineage = ProviderHandleLineage::Forked {
            source: source.clone(),
        };
        assert_eq!(
            child.append(0, identity("parent"), lineage.clone()),
            Err(ProviderHandleError::InvalidFork)
        );
        child.append(0, identity("child"), lineage).unwrap();
        let mut wire = serde_json::to_value(&child).unwrap();
        wire["thread_scope"] = serde_json::Value::String(hex::encode(source.thread_scope.0));
        assert!(serde_json::from_value::<ProviderHandleChain>(wire).is_err());
    }

    #[test]
    fn native_and_external_driver_kinds_use_distinct_wire_names() {
        for (kind, name) in [
            (DriverKind::OctoiiNative, "octoii_native"),
            (DriverKind::External(HarnessDriverKind::Acp), "acp"),
            (DriverKind::External(HarnessDriverKind::Codex), "codex"),
            (DriverKind::External(HarnessDriverKind::Claude), "claude"),
        ] {
            let wire = serde_json::Value::String(name.into());
            assert_eq!(
                serde_json::from_value::<DriverKind>(wire.clone()).unwrap(),
                kind
            );
            assert_eq!(serde_json::to_value(kind).unwrap(), wire);
        }
    }
}
