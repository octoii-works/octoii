use std::rc::Rc;

use octoii_core::schema::Audience;
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{Exposure, ToolDeclaration},
    extension::{LocalFuture, Tool},
    permissions::Effect,
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use siphon_store::ScopeId;

use crate::tool_schema::{native, object, text};
use crate::{Error, Result, ThreadHost, args, thread::signal_thread, with_result};

pub(crate) struct DelegateTool {
    pub(crate) parent: ScopeId,
    pub(crate) host: Option<Rc<dyn ThreadHost>>,
}
impl Tool for DelegateTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "delegate",
            Exposure::Direct,
            "Start an Explorer or Working child thread with a prompt.",
            object(
                json!({ "title": text(), "prompt": text(), "audience": { "enum": ["explorer", "working"] } }),
                &["title", "prompt"],
            ),
        )
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Delegates)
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

impl DelegateTool {
    async fn run(&self, arguments: Value, output: &mut ToolEffectOutput) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Delegate {
            title: String,
            prompt: String,
            audience: Option<Audience>,
        }

        let input: Delegate = args(arguments)?;
        if input.title.trim().is_empty() || input.prompt.trim().is_empty() {
            return Err(Error::invalid("delegation requires a title and prompt"));
        }
        let audience = input.audience.unwrap_or(Audience::Explorer);
        if audience == Audience::Root {
            return Err(Error::Denied(
                "child threads cannot have root audience".to_owned(),
            ));
        }
        let host = self.host.as_deref().ok_or(Error::Missing("thread host"))?;
        let target = host
            .create_child(self.parent, &input.title, audience)
            .await?;
        signal_thread(
            output,
            target,
            json!({ "sender": hex::encode(self.parent.0), "text": input.prompt }),
        );
        Ok(json!({ "scope_id": hex::encode(target.0) }))
    }
}
