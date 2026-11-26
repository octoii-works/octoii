use std::io;
use std::sync::Arc;

use bytes::Bytes;
use siphon_db::{BlobCap, BlobStore};
use siphon_store::{ChunkCrypto, ChunkId, ChunkStore, Durability, StoreError, TieredStore};
use tokio::sync::Mutex;

use crate::transport::ConnectedHub;
use crate::{EdgeError, Result};

/// Publish and lazily read encrypted Siphon blobs for a scope.
pub struct HubBlobAccess<'a, S> {
    local: &'a S,
    hub: Arc<Mutex<ConnectedHub<'a>>>,
    reader: TieredStore<S, HubReadStore<'a>>,
}

impl<'a, S: ChunkStore + Clone> HubBlobAccess<'a, S> {
    pub(crate) fn new(local: &'a S, hub: ConnectedHub<'a>) -> Self {
        let hub = Arc::new(Mutex::new(hub));
        let reader = TieredStore::new(local.clone(), HubReadStore(Arc::clone(&hub)));
        Self { local, hub, reader }
    }

    /// Upload all ciphertext addressed by this capability before publishing a
    /// scope head that references it.
    pub async fn upload_blob(&self, cap: &BlobCap, crypto: &ChunkCrypto) -> Result<()> {
        let ids: Vec<_> = BlobStore::new(&self.reader, crypto)
            .reachable_ids(cap)
            .await?
            .into_iter()
            .collect();
        let _pin = self.local.pin_batch(&ids).await?;
        self.hub.lock().await.upload(self.local, &ids).await
    }

    /// Fetch only the manifest and payload chunks needed for the byte range.
    /// Siphon authenticates and decrypts the result on the local device.
    pub async fn read_blob_range(
        &self,
        cap: &BlobCap,
        crypto: &ChunkCrypto,
        offset: u64,
        len: usize,
    ) -> Result<Bytes> {
        Ok(BlobStore::new(&self.reader, crypto)
            .read_range(cap, offset, len)
            .await?)
    }
}

struct HubReadStore<'a>(Arc<Mutex<ConnectedHub<'a>>>);

impl ChunkStore for HubReadStore<'_> {
    async fn get_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<Option<Bytes>>> {
        let mut hub = self.0.lock().await;
        let mut chunks = Vec::with_capacity(ids.len());
        for id in ids {
            chunks.push(hub.chunk(*id).await.map_err(store_error)?);
        }
        Ok(chunks)
    }

    async fn has_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<bool>> {
        self.0
            .lock()
            .await
            .inventory(ids)
            .await
            .map_err(store_error)
    }

    async fn put_batch(
        &self,
        _chunks: &[(ChunkId, Bytes)],
        _durability: Durability,
    ) -> siphon_store::Result<()> {
        Err(read_only())
    }

    async fn delete_batch(&self, _ids: &[ChunkId]) -> siphon_store::Result<()> {
        Err(read_only())
    }
}

fn read_only() -> StoreError {
    StoreError::Io(io::Error::new(
        io::ErrorKind::Unsupported,
        "hub blob cache is read-only",
    ))
}

fn store_error(error: EdgeError) -> StoreError {
    match error {
        EdgeError::Unauthorized => StoreError::Unauthorized,
        EdgeError::Store(error) => error,
        error => StoreError::Io(io::Error::other(error)),
    }
}
