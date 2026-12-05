use std::{collections::BTreeMap, rc::Rc};

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Registrar, Tool},
    permissions::Effect,
    secrets::SecretRefDescriptor,
    tool_contract::{SecretRequestArgs, SecretRequestMode, ToolEffectInput, ToolEffectOutput},
};
use octoii_e2ee::DeviceId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::{
    Error, Result, args, tool_result,
    tool_schema::{native, object, text},
};

/// A single operation registered by the host on a configured HTTPS MCP server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SecretConsumer {
    server: String,
    tool: String,
    endpoint: Url,
}

impl SecretConsumer {
    pub fn new(server: &str, tool: &str, endpoint: Url) -> Option<Self> {
        if endpoint.scheme() != "https"
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return None;
        }
        let consumer = Self {
            server: server.into(),
            tool: tool.into(),
            endpoint,
        };
        valid_text(&consumer.name(), 256).then_some(consumer)
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn tool(&self) -> &str {
        &self.tool
    }

    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    pub(crate) fn name(&self) -> String {
        format!(
            "{}.{} @ {}",
            self.server,
            self.tool.replace('.', "-"),
            self.endpoint
        )
    }
}

#[derive(Serialize)]
pub struct IssuedSecretRef {
    pub secret_ref: String,
    pub expires_ms: u64,
}

pub enum SecretGrantSource {
    Existing,
    Collected {
        request_digest: [u8; 32],
        signer: DeviceId,
    },
}

#[async_trait::async_trait(?Send)]
pub trait SecretHost {
    /// Only metadata, opaque grants and settlement cross this boundary.
    async fn refs(&self) -> Result<Vec<SecretRefDescriptor>>;

    async fn issue(
        &self,
        effect: DispatchId,
        label: String,
        purpose: String,
        consumer: SecretConsumer,
        source: SecretGrantSource,
    ) -> Result<IssuedSecretRef>;

    async fn call(
        &self,
        secret_ref: &str,
        purpose: &str,
        consumer: &SecretConsumer,
        arguments: Value,
    ) -> Result<()>;
}

enum SecretTool {
    List(Rc<dyn SecretHost>),
    Request {
        host: Rc<dyn SecretHost>,
        consumers: BTreeMap<String, SecretConsumer>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn checked_request(arguments: Value) -> Result<SecretRequestArgs> {
    let request: SecretRequestArgs = args(arguments)?;
    if !valid_text(&request.label, 128)
        || !valid_text(&request.purpose, 512)
        || !valid_text(&request.consumer, 256)
    {
        return Err(Error::invalid(
            "secret requests require a vault key, purpose, and configured consumer",
        ));
    }
    Ok(request)
}

fn target(consumers: &BTreeMap<String, SecretConsumer>, name: &str) -> Result<SecretConsumer> {
    consumers
        .get(name)
        .cloned()
        .ok_or_else(|| Error::invalid("consumer must be a configured HTTPS MCP tool destination"))
}

pub(crate) fn valid_text(value: &str, max_bytes: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

impl Tool for SecretTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        match self {
            Self::List(_) => native(
                "secret.list",
                ToolExposure::Platform,
                ToolInvocation::Script,
                "List vault keys and opaque descriptor IDs for approval requests.",
                object(json!({}), &[]),
            ),
            Self::Request { .. } => native(
                "secret.request",
                ToolExposure::Platform,
                ToolInvocation::Host,
                "Ask the user to authorize a vault credential or collect a new secret via Octoii Security.",
                object(
                    json!({
                        "label": text(),
                        "purpose": text(),
                        "consumer": text(),
                        "mode": { "type": "string", "enum": ["authorize_existing", "collect_new"], "default": "authorize_existing" }
                    }),
                    &["label", "purpose", "consumer"],
                ),
            ),
        }
    }

    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        match self {
            Self::List(_) => args::<Empty>(arguments.clone()).map(|_| Effect::Reads),
            Self::Request { consumers, .. } => checked_request(arguments.clone())
                .and_then(|request| target(consumers, &request.consumer))
                .map(|_| Effect::RequestSecret),
        }
        .map_err(|error| error.to_string())
    }

    fn exec<'a>(
        &'a self,
        id: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let result = match self {
                Self::List(host) => host.refs().await.map(|references| json!(references)),
                Self::Request { host, consumers } => {
                    async {
                        let approval = input.approval.ok_or_else(|| {
                            Error::Denied("secret requests require host-confirmed approval".into())
                        })?;
                        let request = checked_request(input.call.arguments)?;
                        let source = match request.mode {
                            SecretRequestMode::AuthorizeExisting => SecretGrantSource::Existing,
                            SecretRequestMode::CollectNew => SecretGrantSource::Collected {
                                request_digest: approval.request_digest(),
                                signer: approval.signer().map_err(|_| {
                                    Error::Denied("invalid credential approval".into())
                                })?,
                            },
                        };
                        let consumer = target(consumers, &request.consumer)?;
                        let grant = host
                            .issue(id, request.label, request.purpose, consumer, source)
                            .await?;
                        Ok(json!(grant))
                    }
                    .await
                }
            };
            Ok(tool_result(result))
        })
    }
}

pub(crate) fn register(
    registrar: &mut Registrar,
    host: Rc<dyn SecretHost>,
    consumers: BTreeMap<String, SecretConsumer>,
) -> std::result::Result<(), String> {
    registrar.system_tool(Rc::new(SecretTool::List(host.clone())))?;
    registrar.system_tool(Rc::new(SecretTool::Request { host, consumers }))
}
