use std::path::Path;
use std::rc::Rc;

use octoii_core::agent::ViewMutation;
use octoii_core::schema::{VIEW_INDEX, view_key};
use octoii_core::view::{DurableView, ViewIndex, ViewPayload, ViewTarget};
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::{Effect, ToolAccess},
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use siphon_sandbox::Executor;

use crate::{Error, Result, args};
use crate::{
    effect_resource_id, present_view,
    storage::{Storage, StorageSnapshot},
    tool_schema::{array, integer, native, object, tagged, text, variants},
    with_result,
    workspace::ConfinedWorkspace,
};

#[derive(Clone, Copy)]
pub(crate) enum ViewOperation {
    Open,
    SendToUser,
    RenderScene,
    RenderHtml,
    Update,
    Read,
    List,
    Close,
}

pub(crate) struct ViewTool<E> {
    pub(crate) operation: ViewOperation,
    pub(crate) workspace: Rc<ConfinedWorkspace<E>>,
    pub(crate) storage: Rc<dyn Storage>,
}

impl<E: Executor> Tool for ViewTool<E> {
    fn declaration(&self) -> ToolDeclaration {
        let (name, description) = match self.operation {
            ViewOperation::Open => ("view.open", "Open a durable view."),
            ViewOperation::SendToUser => (
                "view.send_to_user",
                "Present a draft or preview during the current turn.",
            ),
            ViewOperation::RenderScene => (
                "view.render_scene",
                "Render a static Octara ScenePacket in a native view.",
            ),
            ViewOperation::RenderHtml => (
                "view.render_html",
                "Render a restricted inline HTML document in the host's webview.",
            ),
            ViewOperation::Update => ("view.update", "Update an existing durable view."),
            ViewOperation::Read => ("view.read", "Read an existing view."),
            ViewOperation::List => ("view.list", "List durable views in the current thread."),
            ViewOperation::Close => ("view.close", "Close an existing view."),
        };
        native(
            name,
            ToolExposure::Platform,
            ToolInvocation::Script,
            description,
            view_schema(self.operation),
        )
    }
    fn access(&self) -> ToolAccess {
        match self.operation {
            ViewOperation::Read | ViewOperation::List => ToolAccess::All,
            _ => ToolAccess::Working,
        }
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        match self.operation {
            ViewOperation::Open | ViewOperation::SendToUser => {
                args::<Present>(arguments.clone()).map(|_| Effect::Calls)
            }
            ViewOperation::RenderScene => {
                args::<RenderScene>(arguments.clone()).map(|_| Effect::Calls)
            }
            ViewOperation::RenderHtml => {
                args::<RenderHtml>(arguments.clone()).map(|_| Effect::Calls)
            }
            ViewOperation::Update => args::<Update>(arguments.clone()).map(|_| Effect::Calls),
            ViewOperation::Read => args::<Id>(arguments.clone()).map(|_| Effect::Reads),
            ViewOperation::Close => args::<Id>(arguments.clone()).map(|_| Effect::Calls),
            ViewOperation::List => args::<Empty>(arguments.clone()).map(|_| Effect::Reads),
        }
        .map_err(|error| error.to_string())
    }
    fn exec<'a>(
        &'a self,
        id: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = self.run(id, input.call.arguments, &mut output).await;
            Ok(with_result(output, result))
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Present {
    title: String,
    content: ViewPayload,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderScene {
    title: String,
    packet: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderHtml {
    title: String,
    html: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    id: String,
    title: Option<String>,
    content: Option<ViewPayload>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

impl<E: Executor> ViewTool<E> {
    async fn run(
        &self,
        effect_id: EffectId,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let present = match self.operation {
            ViewOperation::Open | ViewOperation::SendToUser => {
                Some(args::<Present>(arguments.clone())?)
            }
            ViewOperation::RenderScene => {
                let RenderScene { title, packet } = args(arguments.clone())?;
                Some(Present {
                    title,
                    content: ViewPayload::Target(ViewTarget::Scene {
                        packet: packet.to_string(),
                    }),
                })
            }
            ViewOperation::RenderHtml => {
                let RenderHtml { title, html } = args(arguments.clone())?;
                Some(Present {
                    title,
                    content: ViewPayload::Target(ViewTarget::Html { document: html }),
                })
            }
            _ => None,
        };
        if let Some(Present { title, content }) = present {
            check_view(&title, &content)?;
            let view = present_view(
                output,
                effect_resource_id("view", effect_id),
                title,
                content,
            );
            return Ok(json!({"view_id":view.id,"kind":view.kind()}));
        }
        let storage = self.storage.snapshot().await?;
        match self.operation {
            ViewOperation::Open
            | ViewOperation::SendToUser
            | ViewOperation::RenderScene
            | ViewOperation::RenderHtml => unreachable!("presented above"),
            ViewOperation::Update => {
                let Update { id, title, content } = args(arguments)?;
                let mut view = find_view(storage.as_ref(), &id).await?;
                if let Some(title) = title {
                    view.title = title;
                }
                if let Some(content) = content {
                    if content.kind() != view.kind() {
                        return Err(Error::invalid("view update cannot change view kind"));
                    }
                    view.content = content;
                }
                check_view(&view.title, &view.content)?;
                let result = json!({ "view_id": view.id, "kind": view.kind() });
                output.views.push(ViewMutation::Put(view));
                Ok(result)
            }
            ViewOperation::Read => {
                let Id { id } = args(arguments)?;
                let view = find_view(storage.as_ref(), &id).await?;
                if let ViewPayload::Target(ViewTarget::File { path, .. }) = &view.content {
                    let path = self.workspace.root()?.join(Path::new(path));
                    self.workspace.executor.read_file(&path).await?;
                }
                Ok(serde_json::to_value(view)?)
            }
            ViewOperation::List => {
                args::<Empty>(arguments)?;
                let index: ViewIndex = storage.record(VIEW_INDEX).await?.unwrap_or_default();
                Ok(serde_json::to_value(index)?)
            }
            ViewOperation::Close => {
                let Id { id } = args(arguments)?;
                find_view(storage.as_ref(), &id).await?;
                output.views.push(ViewMutation::Close(id.clone()));
                Ok(json!({ "view_id": id, "open": false }))
            }
        }
    }
}
async fn find_view(storage: &dyn StorageSnapshot, id: &str) -> Result<DurableView> {
    storage
        .record(&view_key(id))
        .await?
        .ok_or(Error::Missing("view"))
}

fn view_schema(operation: ViewOperation) -> Value {
    let content = json!({ "$ref": "#/$defs/ViewContent" });
    let target = json!({ "$ref": "#/$defs/ViewTarget" });
    let mut schema = match operation {
        ViewOperation::Open | ViewOperation::SendToUser => object(
            json!({"title":text(),"content":content}),
            &["title", "content"],
        ),
        ViewOperation::Update => object(
            json!({"id":text(),"title":text(),"content":content}),
            &["id"],
        ),
        ViewOperation::RenderScene => {
            return object(
                json!({"title":text(),"packet":{"type":"object"}}),
                &["title", "packet"],
            );
        }
        ViewOperation::RenderHtml => {
            return object(json!({"title":text(),"html":text()}), &["title", "html"]);
        }
        ViewOperation::Read | ViewOperation::Close => return object(json!({"id":text()}), &["id"]),
        ViewOperation::List => return object(json!({}), &[]),
    };
    let column = object(
        json!({ "id": text(), "label": text(), "target": target }),
        &["id", "label"],
    );
    let row = object(
        json!({ "id": text(), "cells": array(text()), "target": target }),
        &["id", "cells"],
    );
    let metadata = object(
        json!({ "id": text(), "label": text(), "value": text(), "target": target }),
        &["id", "label", "value"],
    );
    let metric = object(
        json!({
            "id": text(), "label": text(), "value": { "type": "number" }, "unit": text(), "detail": text(), "target": target
        }),
        &["id", "label", "value"],
    );
    let checklist = object(
        json!({
            "id": text(), "label": text(), "status": { "enum": ["pass", "fail", "skipped", "pending"] },
            "scope": text(), "detail": text(), "target": target
        }),
        &["id", "label", "status"],
    );
    schema["$defs"] = json!({
        "ViewContent": variants(vec![
            target,
            tagged("type", "detail", json!({ "summary": text(), "markdown": text(), "metadata": array(metadata) }), &["markdown", "metadata"]),
            tagged("type", "table", json!({ "columns": array(column), "rows": array(row), "caption": text() }), &["columns", "rows"]),
            tagged("type", "metrics", json!({ "items": array(metric) }), &["items"]),
            tagged("type", "checklist", json!({ "items": array(checklist) }), &["items"]),
        ]),
        "ViewTarget": variants(vec![
            tagged("kind", "file", json!({ "path": text(), "start_line": integer(), "end_line": integer() }), &["path"]),
            tagged("kind", "diff", json!({ "old": text(), "new": text(), "path": text() }), &[]),
            tagged("kind", "artifact", json!({ "artifact_id": text(), "path": text() }), &["artifact_id"]),
            tagged("kind", "browser", json!({ "page": text() }), &["page"]),
            tagged("kind", "terminal", json!({ "terminal": text() }), &["terminal"]),
        ])
    });
    schema
}
fn check_view(title: &str, content: &ViewPayload) -> Result<()> {
    if title.trim().is_empty() || title.len() > 512 {
        return Err(Error::invalid(
            "view title must be nonempty and at most 512 bytes",
        ));
    }
    if serde_json::to_vec(content)?.len() > 128 * 1024 {
        return Err(Error::invalid("view content exceeds 128 KiB"));
    }
    if let ViewPayload::Target(ViewTarget::File {
        path,
        start_line,
        end_line,
    }) = content
        && (path.is_empty()
            || *start_line == Some(0)
            || *end_line == Some(0)
            || start_line
                .zip(*end_line)
                .is_some_and(|(start, end)| start > end))
    {
        return Err(Error::invalid(
            "file view requires a path and positive ordered line numbers",
        ));
    }
    match content {
        ViewPayload::Target(ViewTarget::Scene { packet }) => validate_scene(packet)?,
        ViewPayload::Target(ViewTarget::Html { document })
            if document.trim().is_empty() || document.len() > 16 * 1024 =>
        {
            return Err(Error::invalid(
                "HTML preview requires a document up to 16 KiB",
            ));
        }
        _ => {}
    }
    Ok(())
}

fn validate_scene(packet: &str) -> Result<()> {
    if packet.len() > 16 * 1024 {
        return Err(Error::invalid("scene packet exceeds 16 KiB"));
    }
    let packet: Value = serde_json::from_str(packet)?;
    let nodes = packet
        .get("nodes")
        .and_then(Value::as_array)
        .filter(|nodes| !nodes.is_empty() && packet["format"] == "octara.scene/2")
        .ok_or_else(|| Error::invalid("scene requires octara.scene/2 and at least one node"))?;
    let mut count = 0;
    let mut pending = nodes.iter().map(|node| (node, 0)).collect::<Vec<_>>();
    while let Some((node, depth)) = pending.pop() {
        count += 1;
        if count > 256 || depth > 24 {
            return Err(Error::invalid(
                "scene must fit in 256 nodes and 24 nested levels",
            ));
        }
        if node.get("press").is_some_and(|value| !value.is_null()) {
            return Err(Error::invalid(
                "model-created scenes cannot bind host commands",
            ));
        }
        let children = node
            .get("children")
            .map(|children| {
                children
                    .as_array()
                    .ok_or_else(|| Error::invalid("scene children must be an array"))
            })
            .transpose()?;
        match node["content"]["kind"].as_str() {
            Some("box") => {}
            Some("text")
                if node["content"]["value"].is_string() && children.is_none_or(Vec::is_empty) => {}
            _ => {
                return Err(Error::invalid(
                    "a scene node requires a box or text content",
                ));
            }
        }
        if let Some(children) = children {
            pending.extend(children.iter().map(|child| (child, depth + 1)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_views_accept_static_nodes_and_reject_host_bindings() {
        let mut packet = json!({
            "format":"octara.scene/2",
            "nodes":[{"content":{"kind":"text","value":"Hello"}}],
        });
        assert!(validate_scene(&packet.to_string()).is_ok());
        packet["nodes"][0]["press"] = json!("host.command");
        assert!(validate_scene(&packet.to_string()).is_err());
        packet["nodes"][0].as_object_mut().unwrap().remove("press");
        packet["nodes"][0]["children"] = json!([{"content":{"kind":"box"}}]);
        assert!(validate_scene(&packet.to_string()).is_err());
    }
}
