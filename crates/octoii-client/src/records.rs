//! Validated reads of shared catalog and memory records.
use std::collections::BTreeMap;

use crate::{Error, Result};
use octoii_core::{
    catalog::{MCP, McpConfig, valid_mcp_server_name},
    memory::{MEMORY_ENTRIES, MemoryEntry},
    schema::decode,
};
use siphon_db::{KeyRange, ScopeReader};
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};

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
            if !valid_mcp_server_name(name) {
                return Err(Error::InvalidService("invalid MCP server name"));
            }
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
