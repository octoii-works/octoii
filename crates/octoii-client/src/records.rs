//! Validated reads of shared profile records.
use std::collections::BTreeMap;

use crate::{Error, Result};
use octoii_core::{
    catalog::{MCP, McpConfig},
    extension::validate_extension_id,
    memory::{MEMORY_ENTRIES, MemoryEntry},
    schema::decode,
    secrets::SECRET_NAMES,
};
use siphon_db::{KeyRange, ScopeReader};
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};

pub async fn read_secret_names<C, R, A, K>(secrets: &ScopeReader<C, R, A, K>) -> Result<Vec<String>>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
{
    let snapshot = secrets.snapshot().await?;
    secrets
        .range(&snapshot, KeyRange::prefix(SECRET_NAMES))
        .await?
        .into_keys()
        .map(|key| {
            str::from_utf8(&key[SECRET_NAMES.len()..])
                .map(str::to_owned)
                .map_err(|_| Error::InvalidService("secret name is not UTF-8"))
        })
        .collect()
}

pub async fn read_mcp_servers<C, R, A, K>(
    catalog: &ScopeReader<C, R, A, K>,
) -> Result<BTreeMap<String, McpConfig>>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
{
    let snapshot = catalog.snapshot().await?;
    catalog
        .range(&snapshot, KeyRange::prefix(MCP))
        .await?
        .into_iter()
        .map(|(key, bytes)| {
            let name = str::from_utf8(&key[MCP.len()..])
                .map_err(|_| Error::InvalidService("MCP server name is not UTF-8"))?;
            validate_extension_id(name)
                .map_err(|_| Error::InvalidService("invalid or reserved MCP server name"))?;
            Ok((name.into(), decode(&bytes)?))
        })
        .collect()
}

pub async fn memory_entries<C, R, A, K>(
    reader: &ScopeReader<C, R, A, K>,
) -> crate::Result<Vec<MemoryEntry>>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
{
    let snapshot = reader.snapshot().await?;
    reader
        .range(&snapshot, KeyRange::prefix(MEMORY_ENTRIES))
        .await?
        .into_values()
        .map(|value| Ok(decode(&value)?))
        .collect()
}
