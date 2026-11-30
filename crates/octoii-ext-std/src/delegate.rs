use std::rc::Rc;

use octoii_core::schema::Audience;
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    handoff::Handoff,
    permissions::Effect,
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use siphon_store::ScopeId;

use crate::tool_schema::{array, native, object, tagged, text, variants};
use crate::{Error, Result, ThreadHost, args, thread::signal_thread, with_result};

pub(crate) struct DelegateTool {
    pub(crate) parent: ScopeId,
    pub(crate) host: Option<Rc<dyn ThreadHost>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delegate {
    title: String,
    handoff: Handoff,
    audience: Option<Audience>,
}

impl Tool for DelegateTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "thread.delegate",
            ToolExposure::Platform,
            ToolInvocation::Script,
            "Start an Explorer or Working child thread with a Markdown handoff.",
            object(
                json!({
                    "title": text(),
                    "handoff": handoff_schema(),
                    "audience": { "enum": ["explorer", "working"] }
                }),
                &["title", "handoff"],
            ),
        )
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        args::<Delegate>(arguments.clone()).map_err(|error| error.to_string())?;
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
        let input: Delegate = args(arguments)?;
        if input.title.trim().is_empty() || input.handoff.narrative.trim().is_empty() {
            return Err(Error::invalid(
                "delegation requires a title and handoff narrative",
            ));
        }
        let audience = input.audience.unwrap_or(Audience::Explorer);
        if audience == Audience::Root {
            return Err(Error::Denied(
                "child threads cannot have root audience".to_owned(),
            ));
        }
        let host = self.host.as_deref().ok_or(Error::Missing("thread host"))?;
        let target = host
            .create_child(self.parent, &input.title, audience, &input.handoff)
            .await?;
        signal_thread(output, target, input.handoff.narrative);
        Ok(json!({ "scope_id": hex::encode(target.0) }))
    }
}

fn handoff_schema() -> Value {
    let scope_id = json!({ "type": "string", "pattern": "^[0-9a-fA-F]{32}$" });
    let line = json!({ "type": "integer", "minimum": 1 });
    let view_anchor = variants(vec![
        tagged("type", "whole", json!({}), &[]),
        tagged("type", "item", json!({ "id": text() }), &["id"]),
        tagged(
            "type",
            "lines",
            json!({ "start": line, "end": line }),
            &["start", "end"],
        ),
        tagged(
            "type",
            "element",
            json!({ "selector": text() }),
            &["selector"],
        ),
    ]);
    let anchors = variants(vec![
        tagged(
            "kind",
            "view_ref",
            json!({ "source": scope_id, "view_id": text(), "anchor": view_anchor }),
            &["source", "view_id", "anchor"],
        ),
        tagged(
            "kind",
            "artifact_id",
            json!({ "source": scope_id, "artifact_id": text() }),
            &["source", "artifact_id"],
        ),
        tagged(
            "kind",
            "scratchpad_key",
            json!({ "source": scope_id, "key": text() }),
            &["source", "key"],
        ),
        tagged(
            "kind",
            "git_ref",
            json!({ "workspace_id": text(), "revision": text() }),
            &["workspace_id", "revision"],
        ),
    ]);
    object(
        json!({
            "narrative": text(),
            "source_thread": object(json!({ "scope_id": scope_id, "seq": line }), &["scope_id", "seq"]),
            "anchors": array(anchors),
            "output_schema": {}
        }),
        &["narrative"],
    )
}
