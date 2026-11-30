//! Long-term memory and reusable skill capabilities provided by the owning profile.

use std::rc::Rc;

use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::{Effect, ToolAccess},
};
use octoii_core::{
    extension::{Context, ContextContributor, Extension, ExtensionRegistrar, Registrar, Section},
    memory::{MemoryEntry, SKILL_SCOPE_TAG},
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;

use crate::tool_schema::{action, native, object, text, variants};
use crate::{Error, Result, args, tool_result};

struct MemoryTool(Option<Rc<dyn MemoryHost>>);
struct SkillsTool(Option<Rc<dyn MemoryHost>>);
impl Extension for SkillsTool {
    fn name(&self) -> &str {
        "workflows"
    }

    fn title(&self) -> &str {
        "Workflows"
    }

    fn description(&self) -> &str {
        "Find reusable skills"
    }

    fn build(
        self: Box<Self>,
        registrar: &mut ExtensionRegistrar<'_>,
    ) -> std::result::Result<(), String> {
        registrar.tool(Rc::<Self>::from(self))
    }
}
impl Tool for MemoryTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "memory",
            ToolExposure::Platform,
            ToolInvocation::Both,
            "Read, search or write long-term user memory.",
            variants(vec![
                action("read", json!({"query":text()}), &[]),
                action("search", json!({"query":text()}), &["query"]),
                action(
                    "write",
                    json!({"id":text(),"title":text(),"body":text(),"scope_tag":text()}),
                    &["id", "title", "body"],
                ),
            ]),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        Ok(
            match args::<MemoryArgs>(arguments.clone()).map_err(|error| error.to_string())? {
                MemoryArgs::Read { .. } | MemoryArgs::Search { .. } => Effect::Reads,
                MemoryArgs::Write { .. } => Effect::Calls,
            },
        )
    }
    fn exec<'a>(
        &'a self,
        _: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            Ok(tool_result(
                memory(self.0.as_deref(), input.call.arguments).await,
            ))
        })
    }
}

impl Tool for SkillsTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "workflows.skills",
            ToolExposure::Platform,
            ToolInvocation::Script,
            "Find reusable skills from memory.",
            object(json!({"query":text()}), &[]),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Reads)
    }
    fn exec<'a>(
        &'a self,
        _: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            Ok(tool_result(
                skills(self.0.as_deref(), input.call.arguments).await,
            ))
        })
    }
}

pub trait MemoryHost {
    fn search<'a>(&'a self, query: &'a str) -> LocalFuture<'a, Vec<MemoryEntry>>;
    fn put<'a>(
        &'a self,
        id: &'a str,
        title: &'a str,
        body: &'a str,
        scope_tag: &'a str,
    ) -> LocalFuture<'a, ()>;
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum MemoryArgs {
    Read {
        query: Option<String>,
    },
    Search {
        query: String,
    },
    Write {
        id: String,
        title: String,
        body: String,
        scope_tag: Option<String>,
    },
}
pub(crate) async fn memory(host: Option<&dyn MemoryHost>, input: Value) -> Result<Value> {
    let host = host.ok_or(Error::Missing("memory scope"))?;
    match args(input)? {
        MemoryArgs::Read { query } => Ok(json!(
            host.search(query.as_deref().unwrap_or(""))
                .await
                .map_err(Error::External)?
        )),
        MemoryArgs::Search { query } => {
            Ok(json!(host.search(&query).await.map_err(Error::External)?))
        }
        MemoryArgs::Write {
            id,
            title,
            body,
            scope_tag,
        } => {
            if id.is_empty() || id.contains('/') || body.len() > 64 * 1024 {
                return Err(Error::invalid("invalid memory entry"));
            }
            host.put(&id, &title, &body, scope_tag.as_deref().unwrap_or("user"))
                .await
                .map_err(Error::External)?;
            Ok(json!({"id":id}))
        }
    }
}
pub(crate) async fn skills(host: Option<&dyn MemoryHost>, input: Value) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Query {
        query: Option<String>,
    }
    let input: Query = args(input)?;
    let host = host.ok_or(Error::Missing("memory scope"))?;
    Ok(json!(
        host.search(input.query.as_deref().unwrap_or(""))
            .await
            .map_err(Error::External)?
            .into_iter()
            .filter(|m| m.scope_tag == SKILL_SCOPE_TAG)
            .collect::<Vec<_>>()
    ))
}
pub(crate) fn register(
    registrar: &mut Registrar,
    host: Option<Rc<dyn MemoryHost>>,
) -> std::result::Result<(), String> {
    registrar.system_tool(Rc::new(MemoryTool(host.clone())))?;
    registrar.extension(Box::new(SkillsTool(host.clone())))?;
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
            let entries = self.host.search("").await?;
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
