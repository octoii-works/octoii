//! Signed peer discovery records stored in the existing encrypted Catalog.

use bytes::Bytes;
use octoii_core::{HostContact, HostId};
use octoii_storage::{ReadView, ScanOrder, StoreError, Volume, WriteOp};

use super::{Result, StateStore, host_error};

use octoii_storage::keys::HOST_CATALOG_PREFIX;
const LIMIT: usize = 256;

fn key(host: HostId) -> Bytes {
    let mut key = Vec::with_capacity(HOST_CATALOG_PREFIX.len() + host.0.len());
    key.extend_from_slice(HOST_CATALOG_PREFIX);
    key.extend_from_slice(&host.0);
    key.into()
}

fn verified(key_bytes: &[u8], bytes: &[u8]) -> Result<HostContact> {
    let contact = HostContact::decode(bytes).map_err(host_error)?;
    if key(contact.host_id).as_ref() != key_bytes {
        return Err(host_error("Host contact belongs to another Catalog key"));
    }
    Ok(contact)
}

impl StateStore {
    pub(crate) async fn put_host_contact(&self, contact: &HostContact) -> Result<()> {
        let bytes = contact.encode().map_err(host_error)?;
        let key = key(contact.host_id);
        let view = self.volumes.open_view(Volume::Catalog).await?;
        let check = if let Some(old) = view.get(&key).await? {
            let previous = verified(&key, &old)?;
            if &previous == contact {
                return Ok(());
            }
            if previous.issued_ms >= contact.issued_ms {
                return Err(host_error("Host contact is older than the Catalog record"));
            }
            WriteOp::ExpectHash {
                key: key.clone(),
                blake3: *blake3::hash(&old).as_bytes(),
            }
        } else {
            let count = view
                .scan_prefix(HOST_CATALOG_PREFIX, ScanOrder::Asc, None, LIMIT)
                .await?;
            if let Some(blob) = count.cold_gap {
                return Err(StoreError::ColdSegmentUnavailable { blob }.into());
            }
            if count.entries.len() >= LIMIT {
                return Err(host_error("Host Catalog is full"));
            }
            WriteOp::ExpectAbsent { key: key.clone() }
        };
        self.commit(
            Volume::Catalog,
            vec![
                check,
                WriteOp::Put {
                    key,
                    value: bytes.into(),
                    blobs: Vec::new(),
                },
            ],
        )
        .await
    }

    pub(crate) async fn host_contacts(&self) -> Result<Vec<HostContact>> {
        let view = self.volumes.open_view(Volume::Catalog).await?;
        let page = view
            .scan_prefix(HOST_CATALOG_PREFIX, ScanOrder::Asc, None, LIMIT + 1)
            .await?;
        if let Some(blob) = page.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        if page.entries.len() > LIMIT {
            return Err(host_error("Host Catalog is full"));
        }
        page.entries
            .into_iter()
            .map(|(key, value)| verified(&key, &value))
            .collect()
    }

    pub(crate) async fn remove_host_contact(&self, host: HostId) -> Result<()> {
        let key = key(host);
        let view = self.volumes.open_view(Volume::Catalog).await?;
        let Some(previous) = view.get(&key).await? else {
            return Ok(());
        };
        self.commit(
            Volume::Catalog,
            vec![
                WriteOp::ExpectHash {
                    key: key.clone(),
                    blake3: *blake3::hash(&previous).as_bytes(),
                },
                WriteOp::Delete { key },
            ],
        )
        .await
    }
}
