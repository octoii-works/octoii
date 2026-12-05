//! Long-term memory and reusable skill capabilities provided by the owning profile.

use std::rc::Rc;

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::{Effect, ToolAccess},
    tool_contract::{ToolEffectInput, ToolEffectOutput, ToolIdempotency},
};
use octoii_core::{
    extension::{Context, ContextContributor, Registrar, Section},
    memory::{MemoryEntry, MemoryPartition, TextEdit},
};
use octoii_e2ee::ScopeId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tool_schema::{integer, native, object, tagged, text, variants};
use crate::{Error, Result, args, tool_error, tool_result};

struct MemoryTool {
    operation: Operation,
    thread: ScopeId,
    host: Option<Rc<dyn MemoryHost>>,
}

#[derive(Clone, Copy)]
enum Operation {
    List,
    Read,
    Search,
    Write,
    Edit,
    Delete,
}

impl Tool for MemoryTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        let scope = json!({ "enum": ["global", "project", "thread"] });
        let (name, description, schema) = match self.operation {
            Operation::List => (
                "memory.list",
                "List entries in global memory or the current project or thread scratchpad.",
                object(json!({"scope": scope}), &[]),
            ),
            Operation::Read => (
                "memory.read",
                "Read an entry in global memory or the current project or thread scratchpad.",
                object(json!({"id":text(), "scope":scope}), &["id"]),
            ),
            Operation::Search => (
                "memory.search",
                "Search within global memory or the current project or thread scratchpad.",
                object(json!({"query":text(), "scope":scope}), &["query"]),
            ),
            Operation::Write => (
                "memory.write",
                "Write a complete entry in the selected memory scope.",
                object(
                    json!({"id":text(),"title":text(),"body":text(),"scope":scope}),
                    &["id", "title", "body"],
                ),
            ),
            Operation::Edit => (
                "memory.edit",
                "Edit an entry in place with an optional expected revision. Patch ranges use UTF-8 byte offsets.",
                object(
                    json!({"id":text(),"scope":scope,"expected_rev":integer(),"operation":text_edit_schema()}),
                    &["id", "operation"],
                ),
            ),
            Operation::Delete => (
                "memory.delete",
                "Delete an entry from global memory or the current project or thread scratchpad.",
                object(json!({"id":text(),"scope":scope}), &["id"]),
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
            Operation::List | Operation::Read | Operation::Search => ToolAccess::All,
            Operation::Write | Operation::Edit | Operation::Delete => ToolAccess::Working,
        }
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        match self.operation {
            Operation::List => args::<List>(arguments.clone()).map(|_| Effect::Reads),
            Operation::Read => args::<Read>(arguments.clone()).map(|_| Effect::Reads),
            Operation::Search => args::<Search>(arguments.clone()).map(|_| Effect::Reads),
            Operation::Write => args::<Write>(arguments.clone()).map(|_| Effect::Calls),
            Operation::Edit => args::<Edit>(arguments.clone()).map(|_| Effect::Calls),
            Operation::Delete => args::<Delete>(arguments.clone()).map(|_| Effect::Calls),
        }
        .map_err(|error| error.to_string())
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move { Ok(self.run(input).await.unwrap_or_else(tool_error)) })
    }
}

impl MemoryTool {
    async fn run(&self, input: ToolEffectInput) -> Result<ToolEffectOutput> {
        let host = self.host.as_deref().ok_or(Error::Missing("memory scope"))?;
        let arguments = input.call.arguments;
        let partition = |scope: Scope| match scope {
            Scope::Global => Ok(MemoryPartition::Global),
            Scope::Thread => Ok(MemoryPartition::Thread(self.thread)),
            Scope::Project => input
                .workspace_id
                .clone()
                .map(MemoryPartition::Project)
                .ok_or(Error::Missing("workspace")),
        };
        let operation = match self.operation {
            Operation::List => {
                let List { scope } = args(arguments)?;
                let entries = host
                    .search(&partition(scope)?, "")
                    .await
                    .map_err(Error::External)?;
                let summaries: Vec<_> = entries
                    .into_iter()
                    .map(|entry| {
                        json!({
                            "id": entry.id,
                            "title": entry.title,
                            "scope_tag": entry.scope_tag,
                            "revision": entry.revision,
                        })
                    })
                    .collect();
                return Ok(tool_result(Ok(json!(summaries))));
            }
            Operation::Read => {
                let Read { id, scope } = args(arguments)?;
                validate_id(&id)?;
                return Ok(tool_result(Ok(json!(
                    host.read(&partition(scope)?, &id)
                        .await
                        .map_err(Error::External)?
                        .ok_or(Error::Missing("memory entry"))?
                ))));
            }
            Operation::Search => {
                let Search { query, scope } = args(arguments)?;
                return Ok(tool_result(Ok(json!(
                    host.search(&partition(scope)?, &query)
                        .await
                        .map_err(Error::External)?
                ))));
            }
            Operation::Write => {
                let data: Write = args(arguments)?;
                MemoryChange::Write {
                    partition: partition(data.scope)?,
                    id: data.id,
                    title: data.title,
                    body: data.body,
                }
            }
            Operation::Edit => {
                let data: Edit = args(arguments)?;
                MemoryChange::Edit {
                    partition: partition(data.scope)?,
                    id: data.id,
                    expected_rev: data.expected_rev,
                    operation: data.operation,
                }
            }
            Operation::Delete => {
                let data: Delete = args(arguments)?;
                MemoryChange::Delete {
                    partition: partition(data.scope)?,
                    id: data.id,
                }
            }
        };
        validate_id(operation.id())?;
        let outcome = host
            .mutate(operation, input.idempotency)
            .await
            .map_err(Error::External)?;
        Ok(match outcome {
            MemoryOutcome::Written { id, revision } => {
                tool_result(Ok(json!({"id": id, "revision": revision})))
            }
            MemoryOutcome::Deleted { id } => tool_result(Ok(json!({"id": id, "deleted": true}))),
            MemoryOutcome::Conflict { id, current_rev } => ToolEffectOutput {
                is_error: true,
                result: json!({
                    "error": "memory entry revision has changed",
                    "code": "revision_conflict",
                    "id": id,
                    "current_rev": current_rev,
                }),
                ..Default::default()
            },
        })
    }
}

pub(crate) fn text_edit_schema() -> Value {
    variants(vec![
        tagged(
            "kind",
            "replace",
            json!({"old":text(),"new":text()}),
            &["old", "new"],
        ),
        tagged("kind", "append", json!({"text":text()}), &["text"]),
        tagged(
            "kind",
            "patch",
            json!({"start":integer(),"end":integer(),"text":text()}),
            &["start", "end", "text"],
        ),
    ])
}

pub trait MemoryHost {
    fn read<'a>(
        &'a self,
        partition: &'a MemoryPartition,
        id: &'a str,
    ) -> LocalFuture<'a, Option<MemoryEntry>>;
    fn search<'a>(
        &'a self,
        partition: &'a MemoryPartition,
        query: &'a str,
    ) -> LocalFuture<'a, Vec<MemoryEntry>>;
    fn mutate(
        &self,
        change: MemoryChange,
        receipt: Option<ToolIdempotency>,
    ) -> LocalFuture<'_, MemoryOutcome>;
}

pub enum MemoryChange {
    Write {
        partition: MemoryPartition,
        id: String,
        title: String,
        body: String,
    },
    Edit {
        partition: MemoryPartition,
        id: String,
        expected_rev: Option<u64>,
        operation: TextEdit,
    },
    Delete {
        partition: MemoryPartition,
        id: String,
    },
}

impl MemoryChange {
    pub fn id(&self) -> &str {
        match self {
            Self::Write { id, .. } | Self::Edit { id, .. } | Self::Delete { id, .. } => id,
        }
    }

    pub fn partition(&self) -> &MemoryPartition {
        match self {
            Self::Write { partition, .. }
            | Self::Edit { partition, .. }
            | Self::Delete { partition, .. } => partition,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum MemoryOutcome {
    Written { id: String, revision: u64 },
    Deleted { id: String },
    Conflict { id: String, current_rev: u64 },
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    #[default]
    Global,
    Project,
    Thread,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    #[serde(default)]
    scope: Scope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    id: String,
    #[serde(default)]
    scope: Scope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    #[serde(default)]
    scope: Scope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    id: String,
    title: String,
    body: String,
    #[serde(default)]
    scope: Scope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    id: String,
    operation: TextEdit,
    expected_rev: Option<u64>,
    #[serde(default)]
    scope: Scope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delete {
    id: String,
    #[serde(default)]
    scope: Scope,
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 256 || id.contains('/') || id.chars().any(char::is_control) {
        return Err(Error::invalid("invalid memory entry ID"));
    }
    Ok(())
}

pub(crate) fn register(
    registrar: &mut Registrar,
    host: Option<Rc<dyn MemoryHost>>,
    thread: ScopeId,
) -> std::result::Result<(), String> {
    for operation in [
        Operation::List,
        Operation::Read,
        Operation::Search,
        Operation::Write,
        Operation::Edit,
        Operation::Delete,
    ] {
        registrar.system_tool(Rc::new(MemoryTool {
            operation,
            thread,
            host: host.clone(),
        }))?;
    }
    if let Some(host) = host {
        registrar.context_contributor(Rc::new(Recall {
            host: host.clone(),
            scope: "user",
        }));
        registrar.context_contributor(Rc::new(Recall {
            host,
            scope: "skill",
        }));
    }
    Ok(())
}

struct Recall {
    host: Rc<dyn MemoryHost>,
    scope: &'static str,
}
impl ContextContributor for Recall {
    fn contribute<'a>(&'a self, _: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>> {
        Box::pin(async move {
            let entries = self.host.search(&MemoryPartition::Global, "").await?;
            let text = entries
                .into_iter()
                .filter(|m| m.scope_tag == self.scope)
                .take(10)
                .map(|m| format!("{}\n{}", m.title, m.body))
                .collect::<Vec<_>>()
                .join("\n\n");
            Ok(if text.is_empty() {
                vec![]
            } else {
                vec![Section {
                    order: 40,
                    name: self.scope.into(),
                    text,
                }]
            })
        })
    }
}
