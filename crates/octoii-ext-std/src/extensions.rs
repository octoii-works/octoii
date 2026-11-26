//! Standard extension composition and shared per-thread resource bindings.
use crate::{BaseExtension, MemoryExtension, SkillsExtension, ToolRuntime};
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::ToolDeclaration,
    extension::{Extension, LocalFuture, Registrar, ThreadCleanup, Tool, ToolAudience},
    permissions::Effect,
};
use serde_json::Value;
use siphon_db::{Scope, WorkPool};
use siphon_sandbox::Executor;
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};
use std::{collections::BTreeMap, path::PathBuf, rc::Rc};

pub struct Bindings {
    tools: BTreeMap<String, Rc<dyn Tool>>,
    pub(crate) memory: Option<Rc<dyn crate::MemoryHost>>,
    cleanup: Rc<dyn ThreadCleanup>,
}
impl Bindings {
    pub fn new<E, C, R, A, K, W>(
        runtime: Rc<ToolRuntime<E>>,
        scope: Rc<Scope<C, R, A, K, W>>,
        clock: Rc<dyn Fn() -> u64>,
    ) -> Self
    where
        E: Executor<Process: Send> + 'static,
        C: ChunkStore + 'static,
        R: RefStore + 'static,
        A: AuthVerifier + 'static,
        K: ScopeKeyResolver + 'static,
        W: WorkPool + 'static,
    {
        let tools = crate::declarations()
            .into_iter()
            .chain(runtime.mcp_declarations().iter().cloned())
            .map(|declaration| {
                let name = declaration.name.clone();
                let tool: Rc<dyn Tool> = Rc::new(BoundTool {
                    declaration,
                    runtime: Rc::clone(&runtime),
                    scope: Rc::clone(&scope),
                    clock: Rc::clone(&clock),
                });
                (name, tool)
            })
            .collect();
        Self {
            tools,
            memory: runtime.memory_host.clone(),
            cleanup: Rc::new(ProcessCleanup(Rc::clone(&runtime))),
        }
    }
    pub(crate) fn named(&self, names: &[&str]) -> Vec<Rc<dyn Tool>> {
        names
            .iter()
            .filter_map(|name| self.tools.get(*name).cloned())
            .collect()
    }
}
struct BoundTool<E: Executor, C, R, A, K, W> {
    declaration: ToolDeclaration,
    runtime: Rc<ToolRuntime<E>>,
    scope: Rc<Scope<C, R, A, K, W>>,
    clock: Rc<dyn Fn() -> u64>,
}
impl<E, C, R, A, K, W> Tool for BoundTool<E, C, R, A, K, W>
where
    E: Executor<Process: Send> + 'static,
    C: ChunkStore + 'static,
    R: RefStore + 'static,
    A: AuthVerifier + 'static,
    K: ScopeKeyResolver + 'static,
    W: WorkPool + 'static,
{
    fn declaration(&self) -> ToolDeclaration {
        self.declaration.clone()
    }
    fn effect(&self, arguments: &Value) -> Result<Effect, String> {
        effect_of(&self.declaration.name, arguments)
    }
    fn audience(&self) -> ToolAudience {
        if matches!(
            self.declaration.name.as_str(),
            "read"
                | "glob"
                | "grep"
                | "view"
                | "thread"
                | "web_fetch"
                | "web_search"
                | "execute"
                | "memory"
                | "skills"
        ) {
            ToolAudience::All
        } else if self.declaration.name == "watch" {
            ToolAudience::Root
        } else {
            ToolAudience::Working
        }
    }
    fn exec<'a>(
        &'a self,
        id: siphon_durable::EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            Ok(self
                .runtime
                .run(&self.scope, id, input, (self.clock)())
                .await)
        })
    }
}

pub fn effect_of(name: &str, args: &Value) -> Result<Effect, String> {
    let action = args["action"].as_str();
    Ok(match name {
        "read" | "glob" | "grep" | "web_fetch" | "web_search" | "skills" | "execute" => {
            Effect::Reads
        }
        "write" | "edit" => Effect::Edits(vec![PathBuf::from(
            args["path"].as_str().ok_or("missing path")?,
        )]),
        "shell" if action == Some("run") => Effect::Runs {
            line: args["command"].as_str().ok_or("missing command")?.into(),
            cwd: args["cwd"].as_str().map(PathBuf::from),
        },
        "shell" if action == Some("status") => Effect::Reads,
        "thread" if action == Some("read") => Effect::Reads,
        "view" if matches!(action, Some("show" | "list")) => Effect::Reads,
        "memory" if matches!(action, Some("read" | "search")) => Effect::Reads,
        "memory" => Effect::Calls,
        "artifact" if matches!(action, Some("read" | "list")) => Effect::Reads,
        "artifact" | "view" | "watch" | "question" => Effect::Calls,
        "delegate" => Effect::Delegates,
        "terminal" if action == Some("status") => Effect::Reads,
        "terminal" if action == Some("open") => Effect::Runs {
            line: args["command"].as_str().unwrap_or("/bin/sh").into(),
            cwd: args["cwd"].as_str().map(PathBuf::from),
        },
        "thread" => Effect::External,
        name if name.starts_with("mcp.") => Effect::External,
        _ => Effect::Acts { tool: name.into() },
    })
}

macro_rules! extension {
    ($name:ident,$id:literal,$title:literal,[$($tool:literal),*])=>{
        pub struct $name { tools:Vec<Rc<dyn Tool>> }
        impl $name { pub fn new(bindings:&Bindings)->Self { Self {tools:bindings.named(&[$($tool),*])} } }
        impl Extension for $name {
            fn name(&self)->&str {$id} fn title(&self)->&str {$title} fn description(&self)->&str {$title}
            fn build(self:Box<Self>,registrar:&mut Registrar)->Result<(),String> { for tool in self.tools {registrar.tool(tool)?;} Ok(()) }
        }
    }
}
extension!(
    CodingExtension,
    "coding",
    "Workspace files and commands",
    ["read", "write", "edit", "glob", "grep", "shell"]
);
extension!(
    ExecuteExtension,
    "execute",
    "Deterministic JavaScript",
    ["execute"]
);
extension!(
    ArtifactExtension,
    "artifact",
    "Immutable artifact files",
    ["artifact"]
);
extension!(ViewExtension, "view", "Unified views", ["view"]);
extension!(
    WebFetchExtension,
    "web-fetch",
    "Fetch public web pages",
    ["web_fetch"]
);
extension!(
    WebSearchExtension,
    "web-search",
    "Search the web",
    ["web_search"]
);
extension!(WatchExtension, "watch", "Durable watches", ["watch"]);
extension!(
    ThreadExtension,
    "thread",
    "Read and message threads",
    ["thread"]
);
extension!(
    DelegateExtension,
    "delegate",
    "Delegate child threads",
    ["delegate"]
);
extension!(QuestionExtension, "question", "Ask the user", ["question"]);

struct ProcessCleanup<E: Executor>(Rc<ToolRuntime<E>>);
impl<E: Executor<Process: Send> + 'static> ThreadCleanup for ProcessCleanup<E> {
    fn deleted<'a>(&'a self, _: &'a str) -> LocalFuture<'a, ()> {
        Box::pin(async move {
            self.0
                .processes
                .close_all()
                .await
                .map_err(|e| e.to_string())
        })
    }
}
pub struct TerminalExtension {
    tools: Vec<Rc<dyn Tool>>,
    cleanup: Rc<dyn ThreadCleanup>,
}
impl TerminalExtension {
    pub fn new(bindings: &Bindings) -> Self {
        Self {
            tools: bindings.named(&["terminal"]),
            cleanup: Rc::clone(&bindings.cleanup),
        }
    }
}
impl Extension for TerminalExtension {
    fn name(&self) -> &str {
        "terminal"
    }
    fn title(&self) -> &str {
        "Streaming terminals"
    }
    fn description(&self) -> &str {
        "Concurrent PTY I/O and lifecycle cleanup"
    }
    fn build(self: Box<Self>, registrar: &mut Registrar) -> Result<(), String> {
        for tool in self.tools {
            registrar.tool(tool)?;
        }
        registrar.on_thread_deleted(self.cleanup);
        Ok(())
    }
}

pub struct McpExtension {
    tools: Vec<Rc<dyn Tool>>,
}
impl McpExtension {
    pub fn new(bindings: &Bindings) -> Self {
        Self {
            tools: bindings
                .tools
                .iter()
                .filter(|(name, _)| name.starts_with("mcp."))
                .map(|(_, tool)| Rc::clone(tool))
                .collect(),
        }
    }
}
impl Extension for McpExtension {
    fn name(&self) -> &str {
        "mcp"
    }
    fn title(&self) -> &str {
        "MCP"
    }
    fn description(&self) -> &str {
        "Bound MCP catalogue"
    }
    fn build(self: Box<Self>, registrar: &mut Registrar) -> Result<(), String> {
        for tool in self.tools {
            registrar.tool(tool)?;
        }
        Ok(())
    }
}
pub fn standard(bindings: &Bindings) -> Vec<Box<dyn Extension>> {
    vec![
        Box::new(BaseExtension),
        Box::new(CodingExtension::new(bindings)),
        Box::new(ExecuteExtension::new(bindings)),
        Box::new(ArtifactExtension::new(bindings)),
        Box::new(ViewExtension::new(bindings)),
        Box::new(WebFetchExtension::new(bindings)),
        Box::new(WebSearchExtension::new(bindings)),
        Box::new(WatchExtension::new(bindings)),
        Box::new(ThreadExtension::new(bindings)),
        Box::new(DelegateExtension::new(bindings)),
        Box::new(QuestionExtension::new(bindings)),
        Box::new(TerminalExtension::new(bindings)),
        Box::new(MemoryExtension::new(bindings)),
        Box::new(SkillsExtension::new(bindings)),
        Box::new(McpExtension::new(bindings)),
    ]
}
