use std::{collections::BTreeMap, path::PathBuf, rc::Rc};

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Registrar, Tool},
    permissions::{Effect, ToolAccess, Writes},
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tool_schema::{action, array, native, object, text, variants};
use crate::{Result, args, tool_result};

#[async_trait::async_trait(?Send)]
pub trait WorkspaceHost {
    async fn apply(&self, operation: WorkspaceRequest, writes: Writes) -> Result<Value>;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePatch {
    pub name: Option<String>,
    pub tracked_folders: Option<Vec<PathBuf>>,
    #[serde(default, deserialize_with = "optional_profile")]
    pub default_profile: Option<Option<String>>,
    pub scripts: Option<BTreeMap<String, String>>,
}

fn optional_profile<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Clone, Copy)]
enum Operation {
    List,
    Read,
    Create,
    Update,
    Delete,
    Clone,
    Hosts,
    Relocate,
    Worktree,
    Git,
}

pub enum WorkspaceRequest {
    List,
    Read {
        id: String,
    },
    Create {
        path: PathBuf,
    },
    Update {
        id: String,
        config: WorkspacePatch,
    },
    Delete {
        id: String,
    },
    Clone {
        id: String,
        path: PathBuf,
    },
    Hosts,
    Relocate {
        id: String,
        new_path: PathBuf,
        move_files: bool,
    },
    Diff {
        id: String,
    },
    Worktree {
        id: String,
        action: WorktreeAction,
    },
    Checkpoint {
        id: String,
        name: String,
    },
}

pub enum WorktreeAction {
    Status,
    List,
    Create {
        branch: String,
        base_ref: Option<String>,
    },
    Remove {
        branch: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    id: String,
    config: WorkspacePatch,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clone {
    id: String,
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Relocate {
    id: String,
    new_path: PathBuf,
    #[serde(default)]
    move_files: bool,
    #[serde(default)]
    target_host: Option<String>,
    #[serde(default)]
    carry_dirty: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Worktree {
    Status {
        id: String,
    },
    List {
        id: String,
    },
    Create {
        id: String,
        branch: String,
        base_ref: Option<String>,
    },
    Remove {
        id: String,
        branch: String,
    },
}

impl Worktree {
    fn request(self) -> WorkspaceRequest {
        let (id, action) = match self {
            Self::Status { id } => (id, WorktreeAction::Status),
            Self::List { id } => (id, WorktreeAction::List),
            Self::Create {
                id,
                branch,
                base_ref,
            } => (id, WorktreeAction::Create { branch, base_ref }),
            Self::Remove { id, branch } => (id, WorktreeAction::Remove { branch }),
        };
        WorkspaceRequest::Worktree { id, action }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum GitAction {
    Diff { id: String },
    Checkpoint { id: String, name: String },
}

impl GitAction {
    fn request(self) -> WorkspaceRequest {
        match self {
            Self::Diff { id } => WorkspaceRequest::Diff { id },
            Self::Checkpoint { id, name } => WorkspaceRequest::Checkpoint { id, name },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

struct WorkspaceTool {
    operation: Operation,
    host: Rc<dyn WorkspaceHost>,
}

impl WorkspaceTool {
    fn request(&self, arguments: Value) -> Result<WorkspaceRequest> {
        Ok(match self.operation {
            Operation::List => {
                args::<Empty>(arguments)?;
                WorkspaceRequest::List
            }
            Operation::Read => WorkspaceRequest::Read {
                id: args::<Id>(arguments)?.id,
            },
            Operation::Create => WorkspaceRequest::Create {
                path: args::<Create>(arguments)?.path,
            },
            Operation::Update => {
                let Update { id, config } = args(arguments)?;
                WorkspaceRequest::Update { id, config }
            }
            Operation::Delete => WorkspaceRequest::Delete {
                id: args::<Id>(arguments)?.id,
            },
            Operation::Clone => {
                let Clone { id, path } = args(arguments)?;
                WorkspaceRequest::Clone { id, path }
            }
            Operation::Hosts => {
                args::<Empty>(arguments)?;
                WorkspaceRequest::Hosts
            }
            Operation::Relocate => {
                let Relocate {
                    id,
                    new_path,
                    move_files,
                    target_host,
                    carry_dirty,
                } = args(arguments)?;
                let _ = (target_host, carry_dirty);
                WorkspaceRequest::Relocate {
                    id,
                    new_path,
                    move_files,
                }
            }
            Operation::Worktree => args::<Worktree>(arguments)?.request(),
            Operation::Git => args::<GitAction>(arguments)?.request(),
        })
    }
}

impl Tool for WorkspaceTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        let id = || object(json!({"id":text()}), &["id"]);
        let empty = || object(json!({}), &[]);
        let (operation, description, schema) = match self.operation {
            Operation::List => ("list", "List authorized project registrations.", empty()),
            Operation::Read => (
                "read",
                "Read an authorized project registration and its host bindings.",
                id(),
            ),
            Operation::Create => (
                "create",
                "Register an existing repository or folder on the local host.",
                object(json!({"path":text()}), &["path"]),
            ),
            Operation::Update => (
                "update",
                "Change the configuration of a registered project.",
                object(
                    json!({
                        "id":text(),
                        "config":object(json!({
                            "name":text(),
                            "tracked_folders":array(text()),
                            "default_profile":{"type":["string","null"]},
                            "scripts":{"type":"object","additionalProperties":text()},
                        }), &[]),
                    }),
                    &["id", "config"],
                ),
            ),
            Operation::Delete => (
                "delete",
                "Remove a project registration while keeping its files.",
                id(),
            ),
            Operation::Clone => (
                "clone",
                "Clone a registered Git repository or copy a registered folder into a new local project.",
                object(json!({"id":text(),"path":text()}), &["id", "path"]),
            ),
            Operation::Hosts => (
                "hosts",
                "List the local host and paired execution hosts.",
                empty(),
            ),
            Operation::Relocate => (
                "relocate",
                "Relocate a registered checkout locally or across an authorized host.",
                object(
                    json!({
                        "id": text(),
                        "new_path": text(),
                        "move_files": { "type": "boolean" },
                        "target_host": text(),
                        "carry_dirty": { "enum": ["none", "patch", "stash_and_patch"] }
                    }),
                    &["id", "new_path"],
                ),
            ),
            Operation::Worktree => (
                "worktree",
                "Inspect, create, or remove clean Octoii-managed Git worktrees.",
                variants(vec![
                    action("status", json!({"id":text()}), &["id"]),
                    action("list", json!({"id":text()}), &["id"]),
                    action(
                        "create",
                        json!({"id":text(),"branch":text(),"base_ref":text()}),
                        &["id", "branch"],
                    ),
                    action(
                        "remove",
                        json!({"id":text(),"branch":text()}),
                        &["id", "branch"],
                    ),
                ]),
            ),
            Operation::Git => (
                "git",
                "Read workspace Git diffs or record hidden Git checkpoints.",
                variants(vec![
                    action("diff", json!({"id":text()}), &["id"]),
                    action(
                        "checkpoint",
                        json!({"id":text(),"name":text()}),
                        &["id", "name"],
                    ),
                ]),
            ),
        };
        native(
            &format!("workspace.{operation}"),
            ToolExposure::Platform,
            ToolInvocation::Script,
            description,
            schema,
        )
    }

    fn access(&self) -> ToolAccess {
        match self.operation {
            Operation::List
            | Operation::Read
            | Operation::Hosts
            | Operation::Worktree
            | Operation::Git => ToolAccess::All,
            _ => ToolAccess::Root,
        }
    }

    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        self.request(arguments.clone())
            .map(|request| match request {
                WorkspaceRequest::List
                | WorkspaceRequest::Read { .. }
                | WorkspaceRequest::Hosts
                | WorkspaceRequest::Diff { .. }
                | WorkspaceRequest::Worktree {
                    action: WorktreeAction::Status | WorktreeAction::List,
                    ..
                } => Effect::Reads,
                WorkspaceRequest::Create { path }
                | WorkspaceRequest::Clone { path, .. }
                | WorkspaceRequest::Relocate { new_path: path, .. } => Effect::Edits(vec![path]),
                WorkspaceRequest::Update { .. }
                | WorkspaceRequest::Delete { .. }
                | WorkspaceRequest::Checkpoint { .. }
                | WorkspaceRequest::Worktree { .. } => Effect::External,
            })
            .map_err(|error| error.to_string())
    }

    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let result = match self.request(input.call.arguments) {
                Ok(request) => self.host.apply(request, input.writes).await,
                Err(error) => Err(error),
            };
            Ok(tool_result(result))
        })
    }
}

pub(crate) fn register(
    registrar: &mut Registrar,
    host: Rc<dyn WorkspaceHost>,
) -> std::result::Result<(), String> {
    for operation in [
        Operation::List,
        Operation::Read,
        Operation::Create,
        Operation::Update,
        Operation::Delete,
        Operation::Clone,
        Operation::Hosts,
        Operation::Relocate,
        Operation::Worktree,
        Operation::Git,
    ] {
        registrar.system_tool(Rc::new(WorkspaceTool {
            operation,
            host: host.clone(),
        }))?;
    }
    Ok(())
}
