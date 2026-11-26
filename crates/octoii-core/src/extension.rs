//! Product capabilities are composed here without concrete extension dependencies.
use crate::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{Exposure, ToolDeclaration},
    permissions::Effect,
    schema::Audience,
};
use octoii_ai::models::Provider;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
};

pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + 'a>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolAudience {
    All,
    Working,
    Root,
}
impl ToolAudience {
    pub fn admits(self, audience: Audience) -> bool {
        match self {
            Self::All => true,
            Self::Working => audience != Audience::Explorer,
            Self::Root => audience == Audience::Root,
        }
    }
}

pub trait Tool {
    fn declaration(&self) -> ToolDeclaration;
    fn effect(&self, arguments: &Value) -> Result<Effect, String>;
    fn audience(&self) -> ToolAudience {
        ToolAudience::Working
    }
    fn exposure(&self) -> Exposure {
        self.declaration().exposure
    }
    fn exec<'a>(&'a self, input: ToolEffectInput) -> LocalFuture<'a, ToolEffectOutput>;
}

pub struct Context<'a> {
    pub thread_id: &'a str,
    pub workspace: Option<&'a Path>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Section {
    pub order: i32,
    pub name: String,
    pub text: String,
}
pub trait Teller {
    fn tell<'a>(&'a self, context: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>>;
}
pub trait WorkspacePreparer {
    fn prepare<'a>(&'a self, thread: &'a str, workspace: &'a Path) -> LocalFuture<'a, PathBuf>;
}
pub trait ThreadCleanup {
    fn deleted<'a>(&'a self, thread: &'a str) -> LocalFuture<'a, ()>;
}
pub trait Extension {
    fn name(&self) -> &str;
    fn title(&self) -> &str;
    fn description(&self) -> &str;
    fn build(self: Box<Self>, registrar: &mut Registrar) -> Result<(), String>;
}

#[derive(Default)]
pub struct Registrar {
    pub tools: BTreeMap<String, Rc<dyn Tool>>,
    pub tellers: Vec<Rc<dyn Teller>>,
    pub providers: Vec<Provider>,
    pub workspace_preparers: Vec<Rc<dyn WorkspacePreparer>>,
    pub on_thread_deleted: Vec<Rc<dyn ThreadCleanup>>,
}
impl Registrar {
    pub fn tool(&mut self, tool: Rc<dyn Tool>) -> Result<(), String> {
        let name = tool.declaration().name;
        if self.tools.contains_key(&name) {
            return Err(format!("duplicate tool {name}"));
        }
        self.tools.insert(name, tool);
        Ok(())
    }
    pub fn teller(&mut self, teller: Rc<dyn Teller>) {
        self.tellers.push(teller);
    }
    pub fn provider(&mut self, provider: Provider) -> Result<(), String> {
        if self.providers.iter().any(|p| p.id == provider.id) {
            return Err(format!("duplicate provider {}", provider.id));
        }
        self.providers.push(provider);
        Ok(())
    }
    pub fn workspace_preparer(&mut self, preparer: Rc<dyn WorkspacePreparer>) {
        self.workspace_preparers.push(preparer);
    }
    pub fn on_thread_deleted(&mut self, cleanup: Rc<dyn ThreadCleanup>) {
        self.on_thread_deleted.push(cleanup);
    }
    pub async fn context(&self, context: &Context<'_>) -> Result<String, String> {
        let mut sections = Vec::new();
        for teller in &self.tellers {
            sections.extend(teller.tell(context).await?);
        }
        sections.sort_by_key(|section| section.order);
        Ok(sections
            .into_iter()
            .map(|s| format!("<{}>\n{}\n</{}>", s.name, s.text, s.name))
            .collect::<Vec<_>>()
            .join("\n"))
    }
    pub async fn prepare_workspace(
        &self,
        thread: &str,
        workspace: &Path,
    ) -> Result<PathBuf, String> {
        let mut path = workspace.to_path_buf();
        for preparer in &self.workspace_preparers {
            path = preparer.prepare(thread, &path).await?;
        }
        Ok(path)
    }
    pub async fn thread_deleted(&self, thread: &str) -> Result<(), String> {
        for cleanup in &self.on_thread_deleted {
            cleanup.deleted(thread).await?;
        }
        Ok(())
    }
}
