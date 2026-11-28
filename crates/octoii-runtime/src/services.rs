use std::{path::PathBuf, rc::Rc};

use octoii_core::catalog::McpTransport;
use octoii_ext_std::{
    ToolServices,
    mcp::{HttpMcpClient, McpClient, StdioMcpClient},
};
use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use siphon_sandbox::Executor;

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
