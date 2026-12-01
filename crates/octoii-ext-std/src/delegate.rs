use std::rc::Rc;

use octoii_core::schema::Audience;
use octoii_core::{
    agent::{ThreadChange, ToolEffectInput, ToolEffectOutput},
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    driver::{DriverBinding, HarnessInstanceRef},
    extension::{LocalFuture, Tool},
    handoff::Handoff,
    permissions::{Effect, Mode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use siphon_store::ScopeId;

use crate::tool_schema::{array, native, object, tagged, text, variants};
use crate::{
    ChildDispatch, ChildKind, Error, Result, ThreadHost, args, thread::signal_thread, with_result,
};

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
    notify_on_settle: Option<bool>,
    batch_id: Option<String>,
    role: Option<String>,
}

impl Tool for DelegateTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "thread.delegate",
            ToolExposure::Platform,
            ToolInvocation::Script,
            "Start an Explorer or Working subagent thread with a Markdown handoff.",
            object(
                json!({
                    "title": text(),
                    "handoff": handoff_schema(),
                    "audience": { "enum": ["explorer", "working"] },
                    "notify_on_settle": { "type": "boolean", "default": true },
                    "batch_id": text(),
                    "role": text()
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
        effect: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = self.run(effect, input, &mut output).await;
            Ok(with_result(output, result))
        })
    }
}

impl DelegateTool {
    async fn run(
        &self,
        effect: EffectId,
        input: ToolEffectInput,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let caller_mode = input.mode;
        let Delegate {
            title,
            handoff,
            audience,
            notify_on_settle,
            batch_id,
            role,
        } = args(input.call.arguments)?;
        let notify_on_settle = notify_on_settle.unwrap_or(true);
        handoff.validate().map_err(Error::invalid)?;
        if title.trim().is_empty() || title.len() > 512 {
            return Err(Error::invalid(
                "delegation requires a title at most 512 bytes",
            ));
        }
        let audience = audience.unwrap_or(Audience::Explorer);
        if audience == Audience::Root {
            return Err(Error::Denied(
                "child threads cannot have root audience".to_owned(),
            ));
        }
        let host = self.host.as_deref().ok_or(Error::Missing("thread host"))?;
        let target = host
            .create_child(
                self.parent,
                effect,
                caller_mode,
                ChildDispatch {
                    title: &title,
                    audience,
                    kind: ChildKind::Subagent {
                        parent_turn: 0,
                        batch_id: batch_id.as_deref(),
                        role: role.as_deref(),
                    },
                    handoff: &handoff,
                    notify_on_settle,
                },
            )
            .await?;
        signal_thread(output, target, String::new());
        if let Some(dispatch) = output.dispatch.as_mut() {
            dispatch.kind = octoii_core::agent::ThreadDispatchKind::Delegate;
            dispatch.handoff = Some(handoff);
            dispatch.notify_on_settle = notify_on_settle;
        }
        Ok(json!({ "scope_id": hex::encode(target.0) }))
    }
}

pub(crate) fn handoff_schema() -> Value {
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

pub(crate) struct HandoffTool {
    pub(crate) host: Rc<dyn ThreadHost>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Switch {
    target_profile: HandoffProfile,
    handoff: Handoff,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HandoffProfile {
    OctoiiNative,
    External { instance: HarnessInstanceRef },
}

impl Tool for HandoffTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "thread.handoff",
            ToolExposure::Platform,
            ToolInvocation::Script,
            "Continue this thread on an authorized driver or account profile after the current turn settles.",
            object(
                json!({
                    "target_profile": variants(vec![
                        tagged("kind", "octoii_native", json!({}), &[]),
                        tagged("kind", "external", json!({
                            "instance":object(json!({
                                "driver":{"enum":["acp","codex","claude"]},
                                "host":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},
                                "instance_id":text(),
                            }), &["driver","host","instance_id"]),
                        }), &["instance"]),
                    ]),
                    "handoff": handoff_schema(),
                }),
                &["target_profile", "handoff"],
            ),
        )
    }

    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        let input: Switch = args(arguments.clone()).map_err(|error| error.to_string())?;
        input.handoff.validate().map_err(str::to_owned)?;
        Ok(Effect::External)
    }

    fn exec<'a>(
        &'a self,
        _: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = self
                .prepare(input.mode, input.call.arguments, &mut output)
                .await;
            Ok(with_result(output, result))
        })
    }
}

impl HandoffTool {
    async fn prepare(
        &self,
        mode: Mode,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let Switch {
            target_profile,
            handoff,
        } = args(arguments)?;
        handoff.validate().map_err(Error::invalid)?;
        let binding: DriverBinding = self
            .host
            .prepare_handoff(mode, target_profile, &handoff)
            .await?;
        let result = json!({"binding":binding,"status":"queued_after_turn"});
        output.thread_change = Some(ThreadChange::Driver { binding, handoff });
        Ok(result)
    }
}
