use std::{path::PathBuf, rc::Rc};

use octoii_core::{
    catalog::{MCP, McpConfig, McpTransport, PREFS, Preferences},
    schema::decode,
};
use octoii_tools::{
    ToolRuntime,
    browser::CdpBrowserDriver,
    mcp::{HttpMcpClient, McpClient, StdioMcpClient},
};
use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use siphon_db::KeyRange;
use siphon_sandbox::Executor;

use crate::{Error, LocalProfile, Result};

pub(crate) async fn configure_tools<E: Executor>(
    profile: &LocalProfile,
    mut tools: ToolRuntime<E>,
) -> Result<ToolRuntime<E>> {
    let catalog = profile.catalog();
    let snapshot = catalog.snapshot().await?;
    if let Some(value) = catalog.get(&snapshot, PREFS).await? {
        let preferences: Preferences = decode(value.as_ref())?;
        if let Some(endpoint) = preferences.browser_cdp_endpoint {
            tools = tools.with_browser(Rc::new(CdpBrowserDriver::new(parse_url(&endpoint)?)?));
        }
    }
    for (key, bytes) in catalog.read_range(&snapshot, KeyRange::prefix(MCP)).await? {
        let name = str::from_utf8(&key[MCP.len()..])
            .map_err(|_| Error::InvalidService("MCP server name is not UTF-8"))?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(Error::InvalidService("invalid MCP server name"));
        }
        let config: McpConfig = decode(&bytes)?;
        let client = mcp_client(profile, config.transport).await?;
        tools = tools.with_mcp(name.into(), client);
    }
    tools.bind_mcp_catalog().await?;
    Ok(tools)
}

async fn mcp_client(profile: &LocalProfile, transport: McpTransport) -> Result<Rc<dyn McpClient>> {
    match transport {
        McpTransport::Stdio { program, args } => Ok(Rc::new(StdioMcpClient::new(
            PathBuf::from(program),
            args,
            Default::default(),
        )?)),
        McpTransport::Http {
            endpoint,
            bearer_secret,
        } => {
            let endpoint = parse_url(&endpoint)?;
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

fn parse_url(value: &str) -> Result<Url> {
    Url::parse(value).map_err(|_| Error::InvalidService("invalid service endpoint"))
}
