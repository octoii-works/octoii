//! Long-term memory and reusable skill capabilities provided by the owning profile.
use crate::{Bindings, Error, Result, args};
use octoii_core::{
    extension::{Context, Extension, LocalFuture, Registrar, Section, Teller, Tool},
    memory::MemoryEntry,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::rc::Rc;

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
            .filter(|m| m.scope_tag == "skill")
            .collect::<Vec<_>>()
    ))
}
pub struct MemoryExtension {
    tools: Vec<Rc<dyn Tool>>,
    host: Option<Rc<dyn MemoryHost>>,
}
pub struct SkillsExtension {
    tools: Vec<Rc<dyn Tool>>,
    host: Option<Rc<dyn MemoryHost>>,
}
impl MemoryExtension {
    pub fn new(bindings: &Bindings) -> Self {
        Self {
            tools: bindings.named(&["memory"]),
            host: bindings.memory.clone(),
        }
    }
}
impl SkillsExtension {
    pub fn new(bindings: &Bindings) -> Self {
        Self {
            tools: bindings.named(&["skills"]),
            host: bindings.memory.clone(),
        }
    }
}
macro_rules! build {
    ($kind:ident,$name:literal,$title:literal,$scope:literal) => {
        impl Extension for $kind {
            fn name(&self) -> &str {
                $name
            }
            fn title(&self) -> &str {
                $title
            }
            fn description(&self) -> &str {
                $title
            }
            fn build(
                self: Box<Self>,
                registrar: &mut Registrar,
            ) -> std::result::Result<(), String> {
                for tool in self.tools {
                    registrar.tool(tool)?;
                }
                if let Some(host) = self.host {
                    registrar.teller(Rc::new(Recall {
                        host,
                        scope: $scope,
                    }));
                }
                Ok(())
            }
        }
    };
}
build!(MemoryExtension, "memory", "Long-term memory", "user");
build!(SkillsExtension, "skills", "Reusable skills", "skill");
struct Recall {
    host: Rc<dyn MemoryHost>,
    scope: &'static str,
}
impl Teller for Recall {
    fn tell<'a>(&'a self, _: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>> {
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
