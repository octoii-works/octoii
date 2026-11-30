use std::rc::Rc;

use octoii_core::{
    agent::{ThreadDispatch, ToolEffectInput, ToolEffectOutput},
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    handoff::Handoff,
    permissions::{Effect, Mode, ToolAccess},
    schema::Audience,
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use siphon_store::ScopeId;

use crate::tool_schema::{integer, native, object, text};
use crate::{Error, Result, args, storage::Storage, with_result};

/// Access to other authorized thread scopes, supplied by the owning node.
#[async_trait::async_trait(?Send)]
pub trait ThreadHost {
    async fn read(&self, target: ScopeId, limit: usize) -> Result<Value>;

    /// Reject unknown targets and incompatible authority before enqueueing a dispatch.
    async fn authorize_dispatch(&self, target: ScopeId, caller_mode: Mode) -> Result<()>;

    /// Open a child Thread Scope whose metadata links to its parent.
    async fn create_child(
        &self,
        parent: ScopeId,
        title: &str,
        audience: Audience,
        handoff: &Handoff,
    ) -> Result<ScopeId>;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    #[serde(default, with = "octoii_core::schema::optional_scope_id")]
    scope_id: Option<ScopeId>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Send {
    #[serde(with = "octoii_core::schema::scope_id")]
    scope_id: ScopeId,
    message: String,
}

#[derive(Clone, Copy)]
pub(crate) enum ThreadOperation {
    Read,
    Send,
}

pub(crate) struct ThreadTool {
    pub(crate) operation: ThreadOperation,
    pub(crate) storage: Rc<dyn Storage>,
    pub(crate) host: Option<Rc<dyn ThreadHost>>,
}

impl Tool for ThreadTool {
    fn declaration(&self) -> ToolDeclaration {
        let (name, description, schema) = match self.operation {
            ThreadOperation::Read => (
                "thread.read",
                "Read recent messages from an authorized thread.",
                object(json!({ "scope_id": text(), "limit": integer() }), &[]),
            ),
            ThreadOperation::Send => (
                "thread.send",
                "Send a durable message to an authorized thread.",
                object(
                    json!({ "scope_id": text(), "message": text() }),
                    &["scope_id", "message"],
                ),
            ),
        };
        native(
            name,
            ToolExposure::Platform,
            ToolInvocation::Script,
            description,
            schema,
        )
    }

    fn access(&self) -> ToolAccess {
        match self.operation {
            ThreadOperation::Read => ToolAccess::All,
            ThreadOperation::Send => ToolAccess::Working,
        }
    }

    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        match self.operation {
            ThreadOperation::Read => args::<Read>(arguments.clone()).map(|_| Effect::Reads),
            ThreadOperation::Send => args::<Send>(arguments.clone()).map(|_| Effect::External),
        }
        .map_err(|error| error.to_string())
    }

    fn exec<'a>(
        &'a self,
        _: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = match self.operation {
                ThreadOperation::Read => self.read(input.call.arguments).await,
                ThreadOperation::Send => self.send(input, &mut output).await,
            };
            Ok(with_result(output, result))
        })
    }
}

impl ThreadTool {
    async fn read(&self, arguments: Value) -> Result<Value> {
        let Read { scope_id, limit } = args(arguments)?;
        let limit = limit.unwrap_or(50).clamp(1, 200);
        if let Some(target) = scope_id.filter(|target| *target != self.storage.scope_id()) {
            let host = self.host.as_deref().ok_or(Error::Missing("thread host"))?;
            return host.read(target, limit).await;
        }
        self.storage.snapshot().await?.timeline(limit).await
    }

    async fn send(&self, input: ToolEffectInput, output: &mut ToolEffectOutput) -> Result<Value> {
        let Send { scope_id, message } = args(input.call.arguments)?;
        if message.trim().is_empty() || message.len() > 64 * 1024 {
            return Err(Error::invalid(
                "thread message must be nonempty and at most 64 KiB",
            ));
        }
        let host = self.host.as_deref().ok_or(Error::Missing("thread host"))?;
        host.authorize_dispatch(scope_id, input.mode).await?;
        signal_thread(output, scope_id, message);
        Ok(json!({ "scope_id": hex::encode(scope_id.0), "status": "queued" }))
    }
}

pub(crate) fn signal_thread(output: &mut ToolEffectOutput, target: ScopeId, text: String) {
    output.dispatch = Some(ThreadDispatch { target, text });
}
