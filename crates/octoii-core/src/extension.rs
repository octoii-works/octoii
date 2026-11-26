//! Product capabilities are composed here without concrete extension dependencies.
use crate::{
    agent::{Invocation, ToolEffectInput, ToolEffectOutput},
    declarations::{Exposure, ToolDeclaration},
    permissions::{Bounds, Effect, Grants, Mode, Writes, weigh},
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
    fn exec<'a>(
        &'a self,
        id: siphon_durable::EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput>;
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
pub trait SessionCleanup {
    fn closed(&self) -> LocalFuture<'_, ()>;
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
    on_session_closed: Vec<Rc<dyn SessionCleanup>>,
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
    /// Script-visible declarations from the registered catalog for this audience.
    pub fn tool_declarations(&self, audience: Audience) -> Vec<ToolDeclaration> {
        self.tools
            .values()
            .filter(|tool| tool.audience().admits(audience))
            .filter_map(|tool| {
                let exposure = tool.exposure();
                (exposure != Exposure::Direct).then(|| ToolDeclaration {
                    exposure,
                    ..tool.declaration()
                })
            })
            .collect()
    }
    /// Admit a scheduled effect against the local catalog before executing it.
    pub fn tool_for(&self, input: &ToolEffectInput) -> Result<&dyn Tool, String> {
        let name = &input.call.name;
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| format!("unknown tool {name}"))?;
        if !tool.audience().admits(input.audience) {
            return Err(format!("{:?} cannot invoke {name}", input.audience));
        }
        let exposure = tool.exposure();
        if !matches!(
            (exposure, input.invocation),
            (Exposure::Both, _)
                | (Exposure::Direct, Invocation::Direct)
                | (Exposure::Script, Invocation::Script)
        ) {
            return Err(format!("{name} is exposed only through {exposure:?}"));
        }
        if input.audience == Audience::Explorer {
            let effect = tool.effect(&input.call.arguments)?;
            weigh(
                &effect,
                Mode::Default,
                input.audience,
                &Grants::default(),
                &Bounds::default(),
            )
            .map_err(|error| error.to_string())?;
            if input.writes != Writes::Workspace {
                return Err("explorer audience requires a confined executor".into());
            }
        }
        Ok(tool.as_ref())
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
    pub fn on_session_closed(&mut self, cleanup: Rc<dyn SessionCleanup>) {
        self.on_session_closed.push(cleanup);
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
    pub async fn session_closed(&self) -> Result<(), String> {
        futures_util::future::join_all(self.on_session_closed.iter().map(|hook| hook.closed()))
            .await
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{declarations::ToolSource, permissions::Effect};
    use serde_json::json;
    use std::cell::Cell;
    struct Probe {
        deleted: Rc<Cell<usize>>,
    }
    impl Tool for Probe {
        fn declaration(&self) -> ToolDeclaration {
            ToolDeclaration {
                name: "probe".into(),
                description: "read-only probe".into(),
                input_schema: json!({"type":"object"}),
                exposure: Exposure::Both,
                source: ToolSource::Native,
            }
        }
        fn effect(&self, _: &Value) -> Result<Effect, String> {
            Ok(Effect::Reads)
        }
        fn audience(&self) -> ToolAudience {
            ToolAudience::All
        }
        fn exec<'a>(
            &'a self,
            _: siphon_durable::EffectId,
            _: ToolEffectInput,
        ) -> LocalFuture<'a, ToolEffectOutput> {
            Box::pin(async { Ok(ToolEffectOutput::default()) })
        }
    }
    impl Teller for Probe {
        fn tell<'a>(&'a self, _: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>> {
            Box::pin(async {
                Ok(vec![
                    Section {
                        order: 2,
                        name: "last".into(),
                        text: "last".into(),
                    },
                    Section {
                        order: 1,
                        name: "first".into(),
                        text: "first".into(),
                    },
                ])
            })
        }
    }
    impl WorkspacePreparer for Probe {
        fn prepare<'a>(&'a self, thread: &'a str, workspace: &'a Path) -> LocalFuture<'a, PathBuf> {
            Box::pin(async move { Ok(workspace.join(thread)) })
        }
    }
    impl ThreadCleanup for Probe {
        fn deleted<'a>(&'a self, _: &'a str) -> LocalFuture<'a, ()> {
            Box::pin(async move {
                self.deleted.set(self.deleted.get() + 1);
                Ok(())
            })
        }
    }
    impl Extension for Probe {
        fn name(&self) -> &str {
            "probe"
        }
        fn title(&self) -> &str {
            "Probe"
        }
        fn description(&self) -> &str {
            "Extension contract probe"
        }
        fn build(self: Box<Self>, registrar: &mut Registrar) -> Result<(), String> {
            let probe = Rc::new(*self);
            registrar.tool(probe.clone())?;
            registrar.teller(probe.clone());
            registrar.workspace_preparer(probe.clone());
            registrar.on_thread_deleted(probe);
            let mut provider = Provider::of(std::sync::Arc::new(octoii_ai::drivers::OPENAI));
            provider.id = "custom-account".into();
            provider.settings.base_url = Some("https://provider.invalid/v1".into());
            registrar.provider(provider)
        }
    }
    #[tokio::test]
    async fn extensions_compose_tools_tellers_custom_providers_preparation_and_cleanup() {
        let deleted = Rc::new(Cell::new(0));
        let mut registrar = Registrar::default();
        Box::new(Probe {
            deleted: Rc::clone(&deleted),
        })
        .build(&mut registrar)
        .unwrap();
        let context = registrar
            .context(&Context {
                thread_id: "thread",
                workspace: None,
            })
            .await
            .unwrap();
        assert!(context.find("<first>").unwrap() < context.find("<last>").unwrap());
        assert_eq!(
            registrar
                .prepare_workspace("thread", Path::new("root"))
                .await
                .unwrap(),
            Path::new("root/thread")
        );
        assert_eq!(registrar.providers[0].id, "custom-account");
        assert_eq!(
            registrar.providers[0].settings.base_url.as_deref(),
            Some("https://provider.invalid/v1")
        );
        assert!(
            registrar
                .tool(Rc::new(Probe {
                    deleted: Rc::clone(&deleted)
                }))
                .is_err()
        );
        registrar.thread_deleted("thread").await.unwrap();
        assert_eq!(deleted.get(), 1);
        assert_eq!(registrar.tools.len(), 1);
    }
}
