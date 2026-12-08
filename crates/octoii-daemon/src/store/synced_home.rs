use bytes::Bytes;
use octoii_storage::{
    Cursor, ReadView, ScanOrder, StoreError, SyncedFileRecord, Volume, WriteOp,
    keys::{USER_FILE_PREFIX, user_file_key},
};

use super::{LEASE_MS, Result, StoreActor, host_error, invalid_store};
use crate::synced_home::{Rows, eligible, quota};

pub(crate) struct CatalogBase {
    cursor: Cursor,
    digest: [u8; 32],
}

async fn read_files(view: &impl ReadView) -> Result<(CatalogBase, Rows)> {
    let mut cursor = None;
    let mut rows = Rows::new();
    let mut charges = (0, 0);
    let mut digest = blake3::Hasher::new_derive_key("octoii/v1/synced-home-catalog");
    loop {
        let page = view
            .scan_prefix(USER_FILE_PREFIX, ScanOrder::Asc, cursor.as_deref(), 32)
            .await?;
        for (key, value) in page.entries {
            let path = key
                .strip_prefix(USER_FILE_PREFIX)
                .and_then(|path| std::str::from_utf8(path).ok())
                .filter(|path| eligible(path))
                .ok_or_else(|| invalid_store("invalid Synced Home Catalog key"))?;
            let row = SyncedFileRecord::decode(&value)?;
            quota(&mut charges, path, row.content.len()).map_err(host_error)?;
            digest
                .update(&(key.len() as u32).to_be_bytes())
                .update(&key)
                .update(blake3::hash(&value).as_bytes());
            rows.insert(path.to_owned(), row);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok((
                CatalogBase {
                    cursor: view.cursor().clone(),
                    digest: *digest.finalize().as_bytes(),
                },
                rows,
            ));
        }
    }
}

impl StoreActor {
    pub(crate) async fn synced_home_snapshot(&self) -> Result<(CatalogBase, Rows)> {
        self.call(|store| {
            Box::pin(async move {
                let volume = Volume::Catalog;
                let id = store.volumes.volume_id(volume);
                if (store.hub_route)(id).map_err(host_error)?.is_some() {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        store.volumes.substrate_mut().refresh_hub(id),
                    )
                    .await
                    .map_err(host_error)??;
                }
                let view = store.volumes.open_view(volume).await?;
                read_files(&view).await
            })
        })
        .await
    }

    pub(crate) async fn commit_synced_home(&self, base: CatalogBase, rows: Rows) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move {
                let writes = rows
                    .into_iter()
                    .map(|(path, row)| {
                        let key = user_file_key(&path)
                            .filter(|_| eligible(&path))
                            .ok_or_else(|| invalid_store("invalid Synced Home Catalog key"))?;
                        Ok(WriteOp::Put {
                            key,
                            value: Bytes::from(row.encode()?),
                            blobs: Vec::new(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let volume = Volume::Catalog;
                let lease = store.volumes.acquire_lease(volume, LEASE_MS).await?;
                let view = store.volumes.open_view(volume).await?;
                let current = view.cursor();
                // Acquiring a lease can advance the Catalog head without changing files.
                if current != &base.cursor && read_files(&view).await?.0.digest != base.digest {
                    return Err(StoreError::HeadConflict {
                        current_hash: Some(current.head_hash()),
                        current_epoch: Some(current.epoch()),
                        current_seq: Some(current.seq()),
                    }
                    .into());
                }
                store
                    .volumes
                    .commit(volume, &lease, Some(current), writes)
                    .await?;
                Ok(())
            })
        })
        .await
    }
}
