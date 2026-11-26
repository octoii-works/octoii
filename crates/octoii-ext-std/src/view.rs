use std::path::Path;

use octoii_core::agent::ViewMutation;
use octoii_core::schema::{VIEW_INDEX, view_key};
use octoii_core::view::{DurableView, ViewIndex, ViewPayload, ViewSummary, ViewTarget};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_sandbox::Executor;

use crate::{Error, Result, Session, Storage, args};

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

impl<E: Executor<Process: Send, PtyControl: Send>, S: Storage> Session<'_, E, S> {
    pub(super) async fn view(&mut self, arguments: Value, slot: usize) -> Result<Value> {
        match args(arguments)? {
            ViewArgs::Present { title, content } => {
                check_view(&title, &content)?;
                let view = self.put_view(self.id("view", slot), title, content);
                Ok(json!({ "view_id": view.id, "kind": view.kind() }))
            }
            ViewArgs::Update { id, title, content } => {
                let mut view = self.find_view(&id).await?;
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
                self.output.views.push(ViewMutation::Put(view));
                Ok(result)
            }
            ViewArgs::Show { id } => {
                let view = self.find_view(&id).await?;
                if let ViewPayload::Target(ViewTarget::File { path, .. }) = &view.content {
                    let path = self.runtime.workspace()?.join(Path::new(path));
                    self.runtime.executor.read_file(&path).await?;
                }
                Ok(serde_json::to_value(view)?)
            }
            ViewArgs::List => {
                let mut index: ViewIndex =
                    self.storage.record(VIEW_INDEX).await?.unwrap_or_default();
                for mutation in &self.output.views {
                    match mutation {
                        ViewMutation::Put(view) => {
                            index.views.insert(view.id.clone(), ViewSummary::from(view));
                        }
                        ViewMutation::Close(id) => {
                            if let Some(view) = index.views.get_mut(id) {
                                view.open = false;
                            }
                        }
                    }
                }
                Ok(serde_json::to_value(index)?)
            }
            ViewArgs::Close { id } => {
                self.find_view(&id).await?;
                self.output.views.push(ViewMutation::Close(id.clone()));
                Ok(json!({ "view_id": id, "open": false }))
            }
        }
    }

    async fn find_view(&self, id: &str) -> Result<DurableView> {
        let mut closed = false;
        for mutation in self.output.views.iter().rev() {
            match mutation {
                ViewMutation::Put(view) if view.id == id => {
                    let mut view = view.clone();
                    view.open &= !closed;
                    return Ok(view);
                }
                ViewMutation::Close(view_id) if view_id == id => closed = true,
                _ => {}
            }
        }
        let mut view: DurableView = self
            .storage
            .record(&view_key(id))
            .await?
            .ok_or(Error::Missing("view"))?;
        view.open &= !closed;
        Ok(view)
    }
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
