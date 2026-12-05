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
    async fn close(&self, page: &str) -> Result<()>;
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

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let (mut socket, _) = connect_async(self.endpoint.as_str())
            .await
            .map_err(Error::external)?;
        let request = json!({
            "id": 1,
            "method": method,
            "params": params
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
            if let Some(error) = response.get("error") {
                return Err(Error::external(error));
            }
            return response
                .get("result")
                .cloned()
                .ok_or_else(|| Error::invalid("CDP returned no result"));
        }
        Err(Error::invalid("CDP closed before returning a response"))
    }
}

#[async_trait(?Send)]
impl BrowserDriver for CdpBrowserDriver {
    async fn open(&self, target: BrowserTarget) -> Result<String> {
        let url = match target {
            BrowserTarget::Url(url) => url.to_string(),
            BrowserTarget::Artifact { media_type, bytes } => artifact_url(&media_type, &bytes)?,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            self.request("Target.createTarget", json!({"url":url,"background":true})),
        )
        .await
        .map_err(Error::external)??;
        result["targetId"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::invalid("CDP returned no page ID"))
    }
    async fn close(&self, page: &str) -> Result<()> {
        let work = async {
            let result = self.request("Target.getTargets", json!({})).await?;
            let targets = result["targetInfos"]
                .as_array()
                .ok_or_else(|| Error::invalid("CDP returned no target list"))?;
            if targets.iter().any(|target| target["targetId"] == page) {
                self.request("Target.closeTarget", json!({"targetId":page}))
                    .await?;
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(15), work)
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
    pages: std::cell::RefCell<std::collections::BTreeSet<String>>,
}
impl BrowserExtension {
    pub fn new(driver: std::rc::Rc<dyn BrowserDriver>) -> Self {
        Self {
            driver,
            artifacts: None,
            pages: Default::default(),
        }
    }
    pub fn with_artifacts(mut self, loader: std::rc::Rc<dyn ArtifactLoader>) -> Self {
        self.artifacts = Some(loader);
        self
    }
    pub fn with_pages(self, pages: impl IntoIterator<Item = String>) -> Self {
        self.pages.borrow_mut().extend(pages);
        self
    }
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
        registrar: &mut octoii_core::extension::ExtensionRegistrar<'_>,
    ) -> std::result::Result<(), String> {
        let extension = std::rc::Rc::<Self>::from(self);
        registrar.tool(extension.clone())?;
        registrar.on_thread_deleted(extension);
        Ok(())
    }
}
impl octoii_core::extension::Tool for BrowserExtension {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> octoii_core::declarations::ToolDeclaration {
        octoii_core::declarations::ToolDeclaration {
            name: "browser.open".into(),
            description: "Open an HTTP(S) URL or an artifact file in a browser View.".into(),
            input_schema: json!({"type":"object","properties":{"action":{"const":"open"},"url":{"type":"string"},"artifact":{"type":"string"},"path":{"type":"string"},"title":{"type":"string"}},"required":["action"],"additionalProperties":false}),
            output_schema: json!({}),
            exposure: octoii_core::declarations::ToolExposure::Platform,
            invocation: octoii_core::declarations::ToolInvocation::Script,
            source: octoii_core::declarations::ToolSource::Native,
        }
    }
    fn effect(&self, _: &Value) -> std::result::Result<octoii_core::permissions::Effect, String> {
        Ok(octoii_core::permissions::Effect::Browses)
    }
    fn exec<'a>(
        &'a self,
        id: octoii_core::proc_kernel::DispatchId,
        input: octoii_core::tool_contract::ToolEffectInput,
    ) -> octoii_core::extension::LocalFuture<'a, octoii_core::tool_contract::ToolEffectOutput> {
        Box::pin(async move {
            use octoii_core::{
                tool_contract::{ToolEffectOutput, ViewMutation},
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
            if args.title.as_ref().is_some_and(|title| title.len() > 512) {
                return Err("browser title exceeds 512 bytes".into());
            }
            let page = self.driver.open(target).await.map_err(|e| e.to_string())?;
            self.pages.borrow_mut().insert(page.clone());
            let id = format!("browser-{}", hex::encode(id.0));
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

impl octoii_core::extension::ThreadCleanup for BrowserExtension {
    fn deleted<'a>(&'a self, _: &'a str) -> octoii_core::extension::LocalFuture<'a, ()> {
        Box::pin(async move {
            let pages = self.pages.borrow().iter().cloned().collect::<Vec<_>>();
            for page in pages {
                self.driver.close(&page).await.map_err(|e| e.to_string())?;
                self.pages.borrow_mut().remove(&page);
            }
            Ok(())
        })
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
    #[tokio::test]
    async fn deleting_a_thread_closes_owned_browser_pages() {
        use octoii_core::{
            extension::Registrar,
            llm::ToolCall,
            permissions::Writes,
            routing::DeviceSelector,
            schema::Audience,
            tool_contract::{Invocation, ToolEffectInput},
        };
        struct Driver(std::cell::RefCell<Vec<String>>);
        #[async_trait(?Send)]
        impl BrowserDriver for Driver {
            async fn open(&self, _: BrowserTarget) -> Result<String> {
                self.0.borrow_mut().push("page".into());
                Ok("page".into())
            }
            async fn close(&self, page: &str) -> Result<()> {
                self.0.borrow_mut().retain(|id| id != page);
                Ok(())
            }
        }
        let driver = std::rc::Rc::new(Driver(Default::default()));
        let mut registrar = Registrar::default();
        registrar
            .extension(Box::new(BrowserExtension::new(driver.clone())))
            .unwrap();
        let input = ToolEffectInput {
            call: ToolCall {
                id: "call".into(),
                name: "browser.open".into(),
                arguments: json!({"action":"open","url":"https://example.invalid"}),
            },
            selector: DeviceSelector::Local,
            caller: octoii_core::declarations::ToolCaller::OctoiiNative,
            invocation: Invocation::Script,
            writes: Writes::Workspace,
            mode: octoii_core::permissions::Mode::Default,
            approval_requirement: None,
            managed_approval: None,
            approval: None,
            idempotency: None,
            audience: Audience::Root,
            workspace_id: None,
        };
        registrar
            .tool_for(&input)
            .unwrap()
            .exec(octoii_core::proc_kernel::DispatchId([1; 16]), input)
            .await
            .unwrap();
        assert_eq!(driver.0.borrow().as_slice(), ["page"]);
        registrar.thread_deleted("thread").await.unwrap();
        assert!(driver.0.borrow().is_empty());
    }
}
