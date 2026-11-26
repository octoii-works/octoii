use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use url::Url;

use crate::{Error, Result};

pub enum BrowserTarget {
    Url(Url),
    Artifact { media_type: String, bytes: Bytes },
}

#[async_trait(?Send)]
pub trait BrowserDriver {
    async fn open(&self, target: BrowserTarget) -> Result<String>;
}

/// Chrome DevTools Protocol browser endpoint configured by the node owner.
pub struct CdpBrowserDriver {
    endpoint: Url,
}

impl CdpBrowserDriver {
    pub fn new(endpoint: Url) -> Result<Self> {
        if !matches!(endpoint.scheme(), "ws" | "wss") || endpoint.host().is_none() {
            return Err(Error::invalid(
                "CDP endpoint must be a browser WebSocket URL",
            ));
        }
        Ok(Self { endpoint })
    }

    async fn create_target(&self, url: &str) -> Result<String> {
        let (mut socket, _) = connect_async(self.endpoint.as_str())
            .await
            .map_err(Error::external)?;
        let request = json!({
            "id": 1,
            "method": "Target.createTarget",
            "params": {"url": url, "background": true}
        });
        socket
            .send(Message::Text(request.to_string().into()))
            .await
            .map_err(Error::external)?;
        while let Some(message) = socket.next().await {
            let message = message.map_err(Error::external)?;
            let Message::Text(text) = message else {
                continue;
            };
            let response: Value = serde_json::from_str(text.as_str())?;
            if response["id"] != 1 {
                continue;
            }
            return response["result"]["targetId"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::external(response["error"].to_string()));
        }
        Err(Error::invalid("CDP closed before returning a page ID"))
    }
}

#[async_trait(?Send)]
impl BrowserDriver for CdpBrowserDriver {
    async fn open(&self, target: BrowserTarget) -> Result<String> {
        let url = match target {
            BrowserTarget::Url(url) => url.to_string(),
            BrowserTarget::Artifact { media_type, bytes } => artifact_url(&media_type, &bytes)?,
        };
        tokio::time::timeout(Duration::from_secs(15), self.create_target(&url))
            .await
            .map_err(Error::external)?
    }
}

fn artifact_url(media_type: &str, bytes: &[u8]) -> Result<String> {
    match media_type {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "application/pdf"
        | "text/plain" | "text/markdown" => Ok(format!(
            "data:{media_type};base64,{}",
            STANDARD.encode(bytes)
        )),
        "text/html" => {
            // Sandbox generated markup in a nested document and deny resource
            // loads from the page itself before parsing untrusted content.
            let source = str::from_utf8(bytes).map_err(Error::external)?;
            let child = format!(
                "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'\">{source}"
            );
            let page = format!(
                "<meta charset=\"utf-8\"><iframe sandbox style=\"width:100%;height:95vh;border:0\" src=\"data:text/html;charset=utf-8;base64,{}\"></iframe>",
                STANDARD.encode(child)
            );
            Ok(format!(
                "data:text/html;charset=utf-8;base64,{}",
                STANDARD.encode(page)
            ))
        }
        _ => Err(Error::invalid(
            "this artifact media type has no browser preview",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_preview_uses_a_sandboxed_embedded_document() {
        let url = artifact_url("text/html", b"<p>report</p>").unwrap();
        let body = STANDARD.decode(url.split_once(',').unwrap().1).unwrap();
        let body = str::from_utf8(&body).unwrap();
        assert!(body.contains("<iframe sandbox"));
        assert!(!body.contains("<p>report</p>"));
        assert!(artifact_url("image/svg+xml", b"<svg/>").is_err());
    }
}

pub trait ArtifactLoader {
    fn load<'a>(
        &'a self,
        artifact: &'a str,
        path: Option<&'a str>,
    ) -> octoii_core::extension::LocalFuture<'a, (String, Bytes)>;
}

pub struct BrowserExtension {
    pub driver: std::rc::Rc<dyn BrowserDriver>,
    pub artifacts: Option<std::rc::Rc<dyn ArtifactLoader>>,
}
impl octoii_core::extension::Extension for BrowserExtension {
    fn name(&self) -> &str {
        "browser"
    }
    fn title(&self) -> &str {
        "Browser"
    }
    fn description(&self) -> &str {
        "Open pages and sandboxed artifact previews."
    }
    fn build(
        self: Box<Self>,
        registrar: &mut octoii_core::extension::Registrar,
    ) -> std::result::Result<(), String> {
        registrar.tool(std::rc::Rc::<Self>::from(self))
    }
}
impl octoii_core::extension::Tool for BrowserExtension {
    fn declaration(&self) -> octoii_core::declarations::ToolDeclaration {
        octoii_core::declarations::ToolDeclaration {
            name: "browser".into(),
            description: "Open an HTTP(S) URL or an artifact file in a browser View.".into(),
            input_schema: json!({"type":"object","properties":{"action":{"const":"open"},"url":{"type":"string"},"artifact":{"type":"string"},"path":{"type":"string"},"title":{"type":"string"}},"required":["action"],"additionalProperties":false}),
            exposure: octoii_core::declarations::Exposure::Both,
            source: octoii_core::declarations::ToolSource::Native,
        }
    }
    fn effect(&self, _: &Value) -> std::result::Result<octoii_core::permissions::Effect, String> {
        Ok(octoii_core::permissions::Effect::Browses)
    }
    fn exec<'a>(
        &'a self,
        input: octoii_core::agent::ToolEffectInput,
    ) -> octoii_core::extension::LocalFuture<'a, octoii_core::agent::ToolEffectOutput> {
        Box::pin(async move {
            use octoii_core::{
                agent::{ToolEffectOutput, ViewMutation},
                view::{DurableView, ViewPayload, ViewTarget},
            };
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Open {
                action: String,
                url: Option<String>,
                artifact: Option<String>,
                path: Option<String>,
                title: Option<String>,
            }
            let args: Open =
                serde_json::from_value(input.call.arguments).map_err(|e| e.to_string())?;
            if args.action != "open" {
                return Err("unknown browser action".into());
            }
            let target = match (args.url, args.artifact) {
                (Some(url), None) => {
                    let url = Url::parse(&url).map_err(|e| e.to_string())?;
                    if !matches!(url.scheme(), "http" | "https")
                        || url.host().is_none()
                        || !url.username().is_empty()
                        || url.password().is_some()
                    {
                        return Err("browser requires an HTTP(S) URL without credentials".into());
                    }
                    BrowserTarget::Url(url)
                }
                (None, Some(artifact)) => {
                    let loader = self
                        .artifacts
                        .as_ref()
                        .ok_or("artifact loader is unavailable")?;
                    let (media_type, bytes) = loader.load(&artifact, args.path.as_deref()).await?;
                    BrowserTarget::Artifact { media_type, bytes }
                }
                _ => return Err("browser.open requires one URL or artifact".into()),
            };
            let page = self.driver.open(target).await.map_err(|e| e.to_string())?;
            let id = format!("browser-{}", input.call.id);
            Ok(ToolEffectOutput {
                result: json!({"page":page,"view_id":id}),
                views: vec![ViewMutation::Put(DurableView {
                    id,
                    title: args.title.unwrap_or_else(|| "Browser".into()),
                    revision: 0,
                    open: true,
                    content: ViewPayload::Target(ViewTarget::Browser { page }),
                })],
                ..Default::default()
            })
        })
    }
}
