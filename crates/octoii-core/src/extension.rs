//! Product capabilities are composed here without concrete extension dependencies.
use crate::{
    declarations::{ToolCaller, ToolDeclaration, ToolExposure, ToolInvocation},
    permissions::{Effect, Mode, ToolAccess, Writes},
    schema::Audience,
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use octoii_ai::models::Provider;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
};

pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + 'a>>;

const SYSTEM_NAMESPACES: &[&str] = &[
    "thread",
    "memory",
    "view",
    "artifact",
    "schedule",
    "secret",
    "workspace",
    "mcp",
    "fs",
    "shell",
    "web",
    "execute",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolPlacement {
    Local,
    /// Workspace I/O uses the executor supplied by the owning host. An unbound
    /// thread uses its embedder's local permissions.
    Workspace,
}

impl ToolPlacement {
    pub fn selector(self, workspace: Option<&str>) -> crate::routing::DeviceSelector {
        use crate::routing::DeviceSelector;
        match (self, workspace) {
            (Self::Workspace, Some(id)) => DeviceSelector::WorkspaceHost(id.into()),
            _ => DeviceSelector::Local,
        }
    }
}

pub trait Tool {
    fn placement(&self) -> ToolPlacement;
    fn declaration(&self) -> ToolDeclaration;
    fn effect(&self, arguments: &Value) -> Result<Effect, String>;
    fn access(&self) -> ToolAccess {
        ToolAccess::Working
    }
    fn exec<'a>(
        &'a self,
        id: crate::proc_kernel::DispatchId,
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
pub trait ContextContributor {
    fn contribute<'a>(&'a self, context: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>>;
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
    fn build(self: Box<Self>, registrar: &mut ExtensionRegistrar<'_>) -> Result<(), String>;
}

pub fn validate_extension_id(id: &str) -> Result<(), String> {
    if !valid_segment(id)
        || SYSTEM_NAMESPACES
            .iter()
            .any(|name| id.eq_ignore_ascii_case(name))
    {
        return Err(format!("invalid or reserved extension ID {id:?}"));
    }
    Ok(())
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 128
        && !matches!(segment, "__proto__" | "prototype" | "constructor")
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub struct RegisteredTool {
    declaration: ToolDeclaration,
    access: ToolAccess,
    placement: ToolPlacement,
    tool: Rc<dyn Tool>,
}

impl RegisteredTool {
    pub fn declaration(&self) -> &ToolDeclaration {
        &self.declaration
    }

    pub fn placement(&self) -> ToolPlacement {
        self.placement
    }

    pub fn access(&self) -> ToolAccess {
        self.access
    }

    pub fn effect(&self, arguments: &Value) -> Result<Effect, String> {
        self.tool.effect(arguments)
    }
}

pub struct ExtensionRegistrar<'a> {
    id: &'a str,
    registrar: &'a mut Registrar,
}

impl ExtensionRegistrar<'_> {
    pub fn tool(&mut self, tool: Rc<dyn Tool>) -> Result<(), String> {
        let declaration = tool.declaration();
        let Some((namespace, operation)) = declaration.name.split_once('.') else {
            return Err(format!("expected tool path {}.<operation>", self.id));
        };
        if namespace != self.id || !valid_segment(operation) {
            return Err(format!(
                "invalid tool path {} for extension {}",
                declaration.name, self.id
            ));
        }
        if declaration.exposure != ToolExposure::Platform
            || declaration.invocation != ToolInvocation::Script
        {
            return Err(format!(
                "extension tool {} requires platform CodeMode exposure",
                declaration.name
            ));
        }
        self.registrar.register_tool(declaration, tool)
    }

    pub fn context_contributor(&mut self, contributor: Rc<dyn ContextContributor>) {
        self.registrar.context_contributor(contributor);
    }

    pub fn provider(&mut self, provider: Provider) -> Result<(), String> {
        self.registrar.provider(provider)
    }

    pub fn workspace_preparer(&mut self, preparer: Rc<dyn WorkspacePreparer>) {
        self.registrar.workspace_preparer(preparer);
    }

    pub fn on_thread_deleted(&mut self, cleanup: Rc<dyn ThreadCleanup>) {
        self.registrar.on_thread_deleted(cleanup);
    }

    pub fn on_session_closed(&mut self, cleanup: Rc<dyn SessionCleanup>) {
        self.registrar.on_session_closed(cleanup);
    }
}

#[derive(Default)]
pub struct Registrar {
    tools: BTreeMap<String, Rc<RegisteredTool>>,
    extensions: BTreeSet<String>,
    context_contributors: Vec<Rc<dyn ContextContributor>>,
    pub providers: Vec<Provider>,
    pub workspace_preparers: Vec<Rc<dyn WorkspacePreparer>>,
    pub on_thread_deleted: Vec<Rc<dyn ThreadCleanup>>,
    on_session_closed: Vec<Rc<dyn SessionCleanup>>,
}
impl Registrar {
    pub fn extension(&mut self, extension: Box<dyn Extension>) -> Result<(), String> {
        let id = extension.name().to_owned();
        validate_extension_id(&id)?;
        if self.extensions.contains(&id) {
            return Err(format!("duplicate extension ID {id}"));
        }
        let mut pending = Self::default();
        extension.build(&mut ExtensionRegistrar {
            id: &id,
            registrar: &mut pending,
        })?;
        for name in pending.tools.keys() {
            self.check_tool_path(name)?;
        }
        for provider in &pending.providers {
            self.check_provider_id(&provider.id)?;
        }
        self.extensions.insert(id);
        self.tools.append(&mut pending.tools);
        self.context_contributors
            .append(&mut pending.context_contributors);
        self.providers.append(&mut pending.providers);
        self.workspace_preparers
            .append(&mut pending.workspace_preparers);
        self.on_thread_deleted
            .append(&mut pending.on_thread_deleted);
        self.on_session_closed
            .append(&mut pending.on_session_closed);
        Ok(())
    }

    pub fn system_tool(&mut self, tool: Rc<dyn Tool>) -> Result<(), String> {
        let declaration = tool.declaration();
        let name = declaration.name.as_str();
        let (namespace, operation) = name.split_once('.').unwrap_or((name, ""));
        if !SYSTEM_NAMESPACES.contains(&namespace)
            || namespace == "mcp"
            || if namespace == "execute" {
                name != "execute" || declaration.invocation != ToolInvocation::Direct
            } else {
                !valid_segment(operation)
            }
        {
            return Err(format!("invalid system tool path {name}"));
        }
        if (name == "secret.request") != (declaration.invocation == ToolInvocation::Host) {
            return Err("only secret.request uses the trusted host invocation".into());
        }
        if matches!(namespace, "fs" | "shell" | "web")
            != (declaration.exposure == ToolExposure::NativeDefault)
        {
            return Err(format!("invalid exposure for system tool {name}"));
        }
        self.register_tool(declaration, tool)
    }

    fn register_tool(
        &mut self,
        mut declaration: ToolDeclaration,
        tool: Rc<dyn Tool>,
    ) -> Result<(), String> {
        self.check_tool_path(&declaration.name)?;
        if declaration.exposure == ToolExposure::Platform && declaration.name != "execute" {
            describe_idempotency(&mut declaration.input_schema);
        }
        self.tools.insert(
            declaration.name.clone(),
            Rc::new(RegisteredTool {
                declaration,
                access: tool.access(),
                placement: tool.placement(),
                tool,
            }),
        );
        Ok(())
    }

    fn check_tool_path(&self, name: &str) -> Result<(), String> {
        let prefix = format!("{name}.");
        let has_child = self
            .tools
            .range(prefix.clone()..)
            .next()
            .is_some_and(|(child, _)| child.starts_with(&prefix));
        if has_child
            || self.tools.contains_key(name)
            || name
                .match_indices('.')
                .any(|(at, _)| self.tools.contains_key(&name[..at]))
        {
            return Err(format!(
                "tool path {name} collides with an existing registration"
            ));
        }
        Ok(())
    }

    pub fn tools(&self) -> impl Iterator<Item = &Rc<RegisteredTool>> {
        self.tools.values()
    }

    pub fn tool_declarations(
        &self,
        caller: ToolCaller,
        audience: Audience,
    ) -> impl Iterator<Item = &ToolDeclaration> {
        self.tools
            .values()
            .filter(move |tool| {
                tool.access.admits(audience) && tool.declaration.exposure.admits(caller)
            })
            .map(|tool| &tool.declaration)
    }
    /// Admit a scheduled effect against the local catalog before executing it.
    pub fn tool_for(&self, input: &ToolEffectInput) -> Result<&dyn Tool, String> {
        let name = &input.call.name;
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| format!("unknown tool {name}"))?;
        if tool.placement.selector(input.workspace_id.as_deref()) != input.selector {
            return Err(format!(
                "{name} execution placement differs from its registration"
            ));
        }
        if !tool.access.admits(input.audience) {
            return Err(format!("{:?} cannot invoke {name}", input.audience));
        }
        if !tool.declaration.exposure.admits(input.caller)
            || !tool.declaration.invocation.permits(input.invocation)
        {
            return Err(format!(
                "{name} is unavailable for this caller or invocation"
            ));
        }
        let effect = tool.effect(&input.call.arguments)?;
        if !ToolAccess::permits_effect(input.audience, input.mode, &effect)
            || (input.audience == Audience::Explorer || input.mode == Mode::Plan)
                && input.writes != Writes::Workspace
        {
            return Err(format!("{name} exceeds the thread's effect authority"));
        }
        Ok(tool.tool.as_ref())
    }
    pub fn context_contributor(&mut self, contributor: Rc<dyn ContextContributor>) {
        self.context_contributors.push(contributor);
    }
    pub fn provider(&mut self, provider: Provider) -> Result<(), String> {
        self.check_provider_id(&provider.id)?;
        self.providers.push(provider);
        Ok(())
    }

    fn check_provider_id(&self, id: &str) -> Result<(), String> {
        if self.providers.iter().any(|provider| provider.id == id) {
            return Err(format!("duplicate provider {id}"));
        }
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
        for contributor in &self.context_contributors {
            sections.extend(contributor.contribute(context).await?);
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

fn describe_idempotency(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let object_schema = match object.get("type") {
        Some(Value::String(kind)) => kind == "object",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
        None => object.contains_key("properties"),
        _ => false,
    };
    if object_schema
        && let Some(properties) = object
            .entry("properties")
            .or_insert_with(|| Value::Object(serde_json::Map::new()))
            .as_object_mut()
    {
        properties.insert(crate::tool_contract::TOOL_IDEMPOTENCY_KEY.into(), serde_json::json!({
            "type": "string", "minLength": 1, "maxLength": 256,
            "description": "Reuse the same key and arguments to retrieve an effectful call's durable receipt.",
        }));
    }
    for union in ["oneOf", "anyOf", "allOf"] {
        if let Some(items) = object.get_mut(union).and_then(Value::as_array_mut) {
            for item in items {
                describe_idempotency(item);
            }
        }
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
        id: &'static str,
        path: &'static str,
        exposure: ToolExposure,
        effect: Effect,
    }
    impl Tool for Probe {
        fn placement(&self) -> crate::extension::ToolPlacement {
            crate::extension::ToolPlacement::Workspace
        }

        fn declaration(&self) -> ToolDeclaration {
            ToolDeclaration {
                name: self.path.into(),
                description: "read-only probe".into(),
                input_schema: json!({"type":"object"}),
                output_schema: json!({}),
                exposure: self.exposure,
                invocation: ToolInvocation::Script,
                source: ToolSource::Native,
            }
        }
        fn effect(&self, _: &Value) -> Result<Effect, String> {
            Ok(self.effect.clone())
        }
        fn access(&self) -> ToolAccess {
            ToolAccess::All
        }
        fn exec<'a>(
            &'a self,
            _: crate::proc_kernel::DispatchId,
            _: ToolEffectInput,
        ) -> LocalFuture<'a, ToolEffectOutput> {
            Box::pin(async { Ok(ToolEffectOutput::default()) })
        }
    }
    impl ContextContributor for Probe {
        fn contribute<'a>(&'a self, _: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>> {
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
            self.id
        }
        fn title(&self) -> &str {
            "Probe"
        }
        fn description(&self) -> &str {
            "Extension contract probe"
        }
        fn build(self: Box<Self>, registrar: &mut ExtensionRegistrar<'_>) -> Result<(), String> {
            let probe = Rc::new(*self);
            registrar.tool(probe.clone())?;
            registrar.context_contributor(probe.clone());
            registrar.workspace_preparer(probe.clone());
            registrar.on_thread_deleted(probe);
            let mut provider = Provider::of(std::sync::Arc::new(octoii_ai::drivers::OPENAI));
            provider.id = "custom-account".into();
            provider.settings.base_url = Some("https://provider.invalid/v1".into());
            registrar.provider(provider)
        }
    }

    fn probe(path: &'static str) -> Probe {
        Probe {
            deleted: Rc::default(),
            id: "probe",
            path,
            exposure: ToolExposure::Platform,
            effect: Effect::Reads,
        }
    }

    #[test]
    fn extension_registrations_cannot_claim_a_reserved_or_unowned_path() {
        for id in SYSTEM_NAMESPACES {
            assert!(validate_extension_id(id).is_err(), "{id}");
        }
        for path in [
            "thread.read",
            "other.read",
            "probe",
            "probe.get.receipt",
            "probe.__proto__",
        ] {
            let mut registrar = Registrar::default();
            assert!(
                registrar.extension(Box::new(probe(path))).is_err(),
                "{path}"
            );
            assert!(registrar.tools().next().is_none());
        }
        let mut registrar = Registrar::default();
        registrar.extension(Box::new(probe("probe.read"))).unwrap();
        assert!(registrar.extension(Box::new(probe("probe.read"))).is_err());
        assert_eq!(registrar.tools().count(), 1);
        assert!(
            registrar
                .extension(Box::new(Probe {
                    id: "other",
                    ..probe("other.read")
                }))
                .is_err()
        );
        assert_eq!(registrar.tools().count(), 1);
        registrar.system_tool(Rc::new(probe("view.list"))).unwrap();
        assert!(registrar.system_tool(Rc::new(probe("view"))).is_err());
        assert!(
            registrar
                .system_tool(Rc::new(probe("view.list.extra")))
                .is_err()
        );
    }

    #[test]
    fn exposure_and_mode_are_revalidated_at_effect_dispatch() {
        use crate::{llm::ToolCall, routing::DeviceSelector, tool_contract::Invocation};

        let mut registrar = Registrar::default();
        registrar
            .system_tool(Rc::new(Probe {
                exposure: ToolExposure::NativeDefault,
                effect: Effect::Calls,
                ..probe("fs.edit")
            }))
            .unwrap();
        assert_eq!(
            registrar
                .tool_declarations(ToolCaller::ExternalHarness, Audience::Root)
                .count(),
            0
        );
        let mut input = ToolEffectInput {
            call: ToolCall {
                id: "edit".into(),
                name: "fs.edit".into(),
                arguments: json!({}),
            },
            selector: DeviceSelector::Local,
            caller: ToolCaller::ExternalHarness,
            invocation: Invocation::Script,
            writes: Writes::Workspace,
            mode: Mode::Default,
            approval_requirement: None,
            managed_approval: None,
            approval: None,
            idempotency: None,
            audience: Audience::Root,
            workspace_id: None,
        };
        assert!(registrar.tool_for(&input).is_err());
        input.caller = ToolCaller::OctoiiNative;
        assert!(registrar.tool_for(&input).is_ok());
        // A workspace tool keeps its declared route independently of its namespace.
        let mut custom = Registrar::default();
        custom.extension(Box::new(probe("probe.read"))).unwrap();
        let mut routed = input.clone();
        routed.call.name = "probe.read".into();
        routed.workspace_id = Some("project".into());
        assert!(custom.tool_for(&routed).is_err());
        routed.selector = DeviceSelector::WorkspaceHost("project".into());
        assert!(custom.tool_for(&routed).is_ok());
        input.mode = Mode::Plan;
        assert!(registrar.tool_for(&input).is_err());
    }

    #[tokio::test]
    async fn extensions_compose_tools_context_custom_providers_preparation_and_cleanup() {
        let deleted = Rc::new(Cell::new(0));
        let mut registrar = Registrar::default();
        registrar
            .extension(Box::new(Probe {
                deleted: Rc::clone(&deleted),
                ..probe("probe.read")
            }))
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
                .extension(Box::new(Probe {
                    deleted: Rc::clone(&deleted),
                    ..probe("probe.read")
                }))
                .is_err()
        );
        registrar.thread_deleted("thread").await.unwrap();
        assert_eq!(deleted.get(), 1);
        assert_eq!(registrar.tools().count(), 1);
    }
}
