use std::{num::NonZeroUsize, path::PathBuf, rc::Rc};

use octoii_core::{extension::Registrar, stream::LiveEventBus};
use siphon_db::{Scope, WorkPool};
use siphon_sandbox::Executor;
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};

use crate::{
    BaseExtension, MemoryHost, Result, SecretHost, ThreadHost, WorkspaceHost,
    artifact::{ArtifactOperation, ArtifactTool},
    coding::{EditTool, GlobTool, GrepTool, ReadTool, WriteTool},
    delegate::{DelegateTool, HandoffTool},
    mcp::{McpClient, McpCloseGroup, McpRegistry},
    process::Processes,
    question::QuestionTool,
    script::{ExecuteRegistration, ScriptResidency, ScriptStepping},
    shell::ShellTool,
    storage::{BlobLoader, BlobStager, ScopeStorage, Storage},
    terminal::TerminalTool,
    view::{ViewOperation, ViewTool},
    web_fetch::WebFetchTool,
    web_search::{WebSearchProvider, WebSearchTool},
    workspace::{ConfinedWorkspace, Workspace},
};

/// Assembles standard extensions for a single thread. Each registered tool
/// retains only the capabilities it uses.
pub struct ToolServices<E> {
    workspace: Workspace<E>,
    storage: Rc<dyn Storage>,
    blobs: Rc<BlobStager>,
    clock: Rc<dyn Fn() -> u64>,
    script_residency: Rc<ScriptResidency>,
    script_stepping: ScriptStepping,
    live: LiveEventBus,
    memory: Option<Rc<dyn MemoryHost>>,
    thread_host: Option<Rc<dyn ThreadHost>>,
    workspace_host: Option<Rc<dyn WorkspaceHost>>,
    secret_host: Option<Rc<dyn SecretHost>>,
    web_search: Option<Rc<dyn WebSearchProvider>>,
    mcp: McpRegistry,
}

impl<E> ToolServices<E> {
    pub fn new<C, R, A, K, W>(
        executor: E,
        workspace_root: Option<PathBuf>,
        scope: Rc<Scope<C, R, A, K, W>>,
        clock: Rc<dyn Fn() -> u64>,
        load: Option<Rc<BlobLoader>>,
    ) -> Self
    where
        C: ChunkStore + 'static,
        R: RefStore + 'static,
        A: AuthVerifier + 'static,
        K: ScopeKeyResolver + 'static,
        W: WorkPool + 'static,
    {
        let storage: Rc<dyn Storage> = Rc::new(ScopeStorage { scope, load });
        Self {
            workspace: Workspace {
                confined: Rc::new(ConfinedWorkspace {
                    executor,
                    root: workspace_root,
                }),
                unrestricted: None,
            },
            blobs: Rc::new(BlobStager::new(storage.clone())),
            storage,
            clock,
            script_residency: Rc::default(),
            script_stepping: ScriptStepping::default(),
            live: LiveEventBus::new(NonZeroUsize::new(256).unwrap()),
            memory: None,
            thread_host: None,
            workspace_host: None,
            secret_host: None,
            web_search: None,
            mcp: McpRegistry::default(),
        }
    }

    pub fn with_unrestricted_executor(mut self, executor: E) -> Self {
        self.workspace.unrestricted = Some(Rc::new(executor));
        self
    }

    pub fn with_live(mut self, live: LiveEventBus) -> Self {
        self.live = live;
        self
    }

    pub fn with_memory(mut self, host: Rc<dyn MemoryHost>) -> Self {
        self.memory = Some(host);
        self
    }

    pub fn with_thread_host(mut self, host: Rc<dyn ThreadHost>) -> Self {
        self.thread_host = Some(host);
        self
    }

    pub fn with_workspace_host(mut self, host: Rc<dyn WorkspaceHost>) -> Self {
        self.workspace_host = Some(host);
        self
    }

    pub fn with_secret_host(mut self, host: Rc<dyn SecretHost>) -> Self {
        self.secret_host = Some(host);
        self
    }

    pub fn with_web_search(mut self, provider: Rc<dyn WebSearchProvider>) -> Self {
        self.web_search = Some(provider);
        self
    }

    pub fn with_mcp(mut self, name: String, client: Rc<dyn McpClient>) -> Self {
        self.mcp.insert(name, client);
        self
    }

    pub async fn bind_mcp_catalog(&mut self) -> Result<()> {
        let result = self.mcp.bind_catalog(self.secret_host.as_ref()).await;
        if result.is_err() {
            self.mcp_close_group().close().await;
        }
        result
    }

    pub fn mcp_close_group(&self) -> McpCloseGroup {
        self.mcp.close_group()
    }

    pub fn blob_stager(&self) -> Rc<BlobStager> {
        self.blobs.clone()
    }

    pub fn with_script_stepping(mut self, stepping: ScriptStepping) -> Self {
        self.script_stepping = stepping;
        self
    }

    pub fn script_residency(&self) -> Rc<ScriptResidency> {
        self.script_residency.clone()
    }
}

impl<E: Executor<Process: Send, PtyControl: Send> + 'static> ToolServices<E> {
    /// Register host extensions first so execute can snapshot the complete catalog.
    pub fn register_standard(&self, registrar: &mut Registrar) -> std::result::Result<(), String> {
        let workspace = Rc::new(Workspace {
            confined: self.workspace.confined.clone(),
            unrestricted: self.workspace.unrestricted.clone(),
        });
        let processes = Rc::new(Processes::new(
            self.storage.scope_id(),
            workspace.clone(),
            self.clock.clone(),
            self.live.clone(),
        ));
        registrar.extension(Box::new(BaseExtension))?;
        registrar.system_tool(Rc::new(ReadTool {
            workspace: workspace.clone(),
            blobs: self.blobs.clone(),
        }))?;
        registrar.system_tool(Rc::new(WriteTool {
            workspace: workspace.clone(),
        }))?;
        registrar.system_tool(Rc::new(EditTool {
            workspace: workspace.clone(),
        }))?;
        registrar.system_tool(Rc::new(GlobTool {
            workspace: workspace.clone(),
        }))?;
        registrar.system_tool(Rc::new(GrepTool {
            workspace: workspace.clone(),
        }))?;
        registrar.system_tool(Rc::new(ShellTool {
            workspace: workspace.clone(),
            processes: processes.clone(),
        }))?;
        for operation in [
            ArtifactOperation::Create,
            ArtifactOperation::Read,
            ArtifactOperation::Edit,
            ArtifactOperation::Update,
        ] {
            registrar.system_tool(Rc::new(ArtifactTool {
                operation,
                workspace: workspace.confined.clone(),
                storage: self.storage.clone(),
                blobs: self.blobs.clone(),
            }))?;
        }
        for operation in [
            ViewOperation::List,
            ViewOperation::Read,
            ViewOperation::Open,
            ViewOperation::Update,
            ViewOperation::Close,
            ViewOperation::SendToUser,
            ViewOperation::RenderScene,
            ViewOperation::RenderHtml,
        ] {
            registrar.system_tool(Rc::new(ViewTool {
                operation,
                workspace: workspace.confined.clone(),
                storage: self.storage.clone(),
            }))?;
        }
        registrar.system_tool(Rc::new(WebFetchTool))?;
        registrar.system_tool(Rc::new(WebSearchTool(self.web_search.clone())))?;
        crate::watch::register(registrar, self.clock.clone(), self.storage.clone())?;
        crate::thread::register(registrar, self.storage.clone(), self.thread_host.clone())?;
        registrar.system_tool(Rc::new(DelegateTool {
            parent: self.storage.scope_id(),
            host: self.thread_host.clone(),
        }))?;
        if let Some(host) = &self.thread_host {
            registrar.system_tool(Rc::new(HandoffTool { host: host.clone() }))?;
        }
        registrar.system_tool(Rc::new(QuestionTool))?;
        TerminalTool {
            workspace,
            processes,
        }
        .register(registrar)?;
        crate::memory::register(registrar, self.memory.clone(), self.storage.scope_id())?;
        if let Some(host) = &self.workspace_host {
            crate::workspace_tools::register(registrar, host.clone())?;
        }
        if let Some(host) = &self.secret_host {
            crate::secret::register(registrar, host.clone(), self.mcp.secret_consumers())?;
        }
        self.mcp.register(registrar)?;
        ExecuteRegistration::new(
            self.storage.clone(),
            self.blobs.clone(),
            self.clock.clone(),
            self.script_residency.clone(),
            self.script_stepping,
        )
        .register(registrar)
    }
}
