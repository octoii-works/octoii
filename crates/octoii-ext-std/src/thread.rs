use std::rc::Rc;

use octoii_core::{
    agent::{CrossScopeSignal, THREAD_SIGNAL_TOPIC},
    schema::Audience,
};
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{Exposure, ToolDeclaration},
    extension::{LocalFuture, Tool, ToolAudience},
    permissions::Effect,
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use siphon_store::ScopeId;

use crate::tool_schema::{action, integer, native, text, variants};
use crate::{Error, Result, args, storage::Storage, with_result};

/// Access to other authorized thread scopes, supplied by the owning node.
#[async_trait::async_trait(?Send)]
pub trait ThreadHost {
    async fn read(&self, target: ScopeId, limit: usize) -> Result<Value>;

    /// Open a child Thread Scope whose metadata links to its parent.
    async fn create_child(
        &self,
        parent: ScopeId,
        title: &str,
        audience: Audience,
    ) -> Result<ScopeId>;
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Thread {
    Read {
        #[serde(default, with = "octoii_core::schema::optional_scope_id")]
        scope_id: Option<ScopeId>,
        limit: Option<usize>,
    },
    Send {
        #[serde(with = "octoii_core::schema::scope_id")]
        scope_id: ScopeId,
        message: String,
    },
}
pub(crate) struct ThreadTool {
    pub(crate) storage: Rc<dyn Storage>,
    pub(crate) host: Option<Rc<dyn ThreadHost>>,
}
impl Tool for ThreadTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "thread",
            Exposure::Script,
            "Read an authorized thread or send a durable signal to it.",
            variants(vec![
                action(
                    "read",
                    json!({ "scope_id": text(), "limit": integer() }),
                    &[],
                ),
                action(
                    "send",
                    json!({ "scope_id": text(), "message": text() }),
                    &["scope_id", "message"],
                ),
            ]),
        )
    }
    fn audience(&self) -> ToolAudience {
        ToolAudience::All
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        Ok(
            match args::<Thread>(arguments.clone()).map_err(|error| error.to_string())? {
                Thread::Read { .. } => Effect::Reads,
                Thread::Send { .. } => Effect::External,
            },
        )
    }
    fn exec<'a>(
        &'a self,
        _: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = self.run(input.call.arguments, &mut output).await;
            Ok(with_result(output, result))
        })
    }
}

impl ThreadTool {
    async fn run(&self, arguments: Value, output: &mut ToolEffectOutput) -> Result<Value> {
        match args(arguments)? {
            Thread::Read { scope_id, limit } => {
                let limit = limit.unwrap_or(50).clamp(1, 200);
                if let Some(target) = scope_id.filter(|target| *target != self.storage.scope_id()) {
                    let host = self.host.as_deref().ok_or(Error::Missing("thread host"))?;
                    return host.read(target, limit).await;
                }
                self.storage.snapshot().await?.timeline(limit).await
            }
            Thread::Send { scope_id, message } => {
                if message.trim().is_empty() || message.len() > 64 * 1024 {
                    return Err(Error::invalid(
                        "thread message must be nonempty and at most 64 KiB",
                    ));
                }
                signal_thread(
                    output,
                    scope_id,
                    json!({ "sender": hex::encode(self.storage.scope_id().0), "text": message }),
                );
                Ok(json!({ "scope_id": hex::encode(scope_id.0), "status": "queued" }))
            }
        }
    }
}
pub(crate) fn signal_thread(output: &mut ToolEffectOutput, target: ScopeId, payload: Value) {
    output.signals.push(CrossScopeSignal {
        target,
        topic: String::from_utf8_lossy(THREAD_SIGNAL_TOPIC).into_owned(),
        payload,
    });
}
