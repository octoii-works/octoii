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
    tool_schema::{action, array, integer, native, object, tagged, text, variants},
    with_result,
    workspace::ConfinedWorkspace,
};

pub(crate) struct ViewTool<E> {
    pub(crate) workspace: Rc<ConfinedWorkspace<E>>,
    pub(crate) storage: Rc<dyn Storage>,
}

impl<E: Executor> Tool for ViewTool<E> {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "view",
            ToolExposure::Platform,
            ToolInvocation::Both,
            "Present, update, inspect, list, or close a durable view. Use the returned view_id in the system's Markdown view reference syntax.",
            view_schema(),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        Ok(
            match args::<ViewArgs>(arguments.clone()).map_err(|error| error.to_string())? {
                ViewArgs::Show { .. } | ViewArgs::List => Effect::Reads,
                ViewArgs::Present { .. } | ViewArgs::Update { .. } | ViewArgs::Close { .. } => {
                    Effect::Calls
                }
            },
        )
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
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum ViewArgs {
    Present {
        title: String,
        content: ViewPayload,
    },
    Update {
        id: String,
        title: Option<String>,
        content: Option<ViewPayload>,
    },
    Show {
        id: String,
    },
    Close {
        id: String,
    },
    List,
}

impl<E: Executor> ViewTool<E> {
    async fn run(
        &self,
        effect_id: EffectId,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let storage = self.storage.snapshot().await?;
        match args(arguments)? {
            ViewArgs::Present { title, content } => {
                check_view(&title, &content)?;
                let view = present_view(
                    output,
                    effect_resource_id("view", effect_id),
                    title,
                    content,
                );
                Ok(json!({ "view_id": view.id, "kind": view.kind() }))
            }
            ViewArgs::Update { id, title, content } => {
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
            ViewArgs::Show { id } => {
                let view = find_view(storage.as_ref(), &id).await?;
                if let ViewPayload::Target(ViewTarget::File { path, .. }) = &view.content {
                    let path = self.workspace.root()?.join(Path::new(path));
                    self.workspace.executor.read_file(&path).await?;
                }
                Ok(serde_json::to_value(view)?)
            }
            ViewArgs::List => {
                let index: ViewIndex = storage.record(VIEW_INDEX).await?.unwrap_or_default();
                Ok(serde_json::to_value(index)?)
            }
            ViewArgs::Close { id } => {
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

fn view_schema() -> Value {
    let content = json!({ "$ref": "#/$defs/ViewContent" });
    let target = json!({ "$ref": "#/$defs/ViewTarget" });
    let mut schema = variants(vec![
        action(
            "present",
            json!({ "title": text(), "content": content }),
            &["title", "content"],
        ),
        action(
            "update",
            json!({ "id": text(), "title": text(), "content": content }),
            &["id"],
        ),
        action("show", json!({ "id": text() }), &["id"]),
        action("list", json!({}), &[]),
        action("close", json!({ "id": text() }), &["id"]),
    ]);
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
    Ok(())
}
