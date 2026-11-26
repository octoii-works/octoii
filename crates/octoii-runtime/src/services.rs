use std::{collections::BTreeMap, path::PathBuf, rc::Rc};

use octoii_core::{
    catalog::{MCP, McpConfig, McpTransport, valid_mcp_server_name},
    schema::decode,
};
use octoii_ext_std::{
    ToolServices,
    mcp::{HttpMcpClient, McpClient, StdioMcpClient},
};
use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use siphon_db::{KeyRange, ScopeReader};
use siphon_sandbox::Executor;
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};

use crate::{Error, LocalProfile, Result};

pub(crate) async fn configure_tools<E: Executor>(
    profile: &LocalProfile,
    mut tools: ToolServices<E>,
) -> Result<ToolServices<E>> {
    for (name, config) in profile.mcp_servers().await? {
        let client = mcp_client(profile, config.transport).await?;
        tools = tools.with_mcp(name, client);
    }
    tools.bind_mcp_catalog().await?;
    Ok(tools)
}

impl LocalProfile {
    pub async fn mcp_tool_names(&self, name: &str) -> Result<Vec<String>> {
        let config = self
            .mcp_servers()
            .await?
            .remove(name)
            .ok_or(Error::InvalidService("unknown MCP server"))?;
        let client = mcp_client(self, config.transport).await?;
        let result = client.list_tools().await;
        client.close().await;
        Ok(result?.into_iter().map(|tool| tool.name).collect())
    }
}

pub(crate) async fn read_mcp_servers<C, R, A, K>(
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

async fn mcp_client(profile: &LocalProfile, transport: McpTransport) -> Result<Rc<dyn McpClient>> {
    match transport {
        McpTransport::Stdio { program, args, env } => Ok(Rc::new(StdioMcpClient::new(
            PathBuf::from(program),
            args,
            env,
        )?)),
        McpTransport::Http {
            endpoint,
            bearer_secret,
        } => {
            let endpoint = mcp_http_endpoint(&endpoint)?;
            let mut headers = HeaderMap::new();
            if let Some(name) = bearer_secret {
                let secret = profile
                    .secret(&name)
                    .await?
                    .ok_or(Error::InvalidService("missing MCP credential"))?;
                let mut authorization = HeaderValue::from_str(&format!("Bearer {}", secret.value))
                    .map_err(|_| Error::InvalidService("invalid MCP credential"))?;
                authorization.set_sensitive(true);
                headers.insert(AUTHORIZATION, authorization);
            }
            Ok(Rc::new(HttpMcpClient::new(endpoint, headers)?))
        }
    }
}

pub(crate) fn mcp_http_endpoint(value: &str) -> Result<Url> {
    let endpoint = Url::parse(value)
        .map_err(|_| Error::InvalidService("MCP HTTP endpoint must be a valid URL"))?;
    HttpMcpClient::validate_endpoint(&endpoint)?;
    Ok(endpoint)
}
