use std::{num::NonZeroUsize, path::PathBuf, rc::Rc};

use octoii_core::{extension::Registrar, stream::LiveEventBus};
use siphon_db::{Scope, WorkPool};
use siphon_sandbox::Executor;
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};

use crate::{
    BaseExtension, Error, MemoryHost, Result, ShellCapture, ThreadHost,
    artifact::ArtifactTool,
    coding::{EditTool, GlobTool, GrepTool, ReadTool, WriteTool},
    delegate::DelegateTool,
    mcp::{McpClient, McpCloseGroup, McpRegistry},
    process::Processes,
    question::QuestionTool,
    script::ExecuteRegistration,
    shell::ShellTool,
    storage::{BlobLoader, BlobStager, ScopeStorage, Storage},
    terminal::TerminalTool,
    thread::{ThreadOperation, ThreadTool},
    view::ViewTool,
    watch::WatchTool,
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
    live: LiveEventBus,
    capture: Option<Rc<ShellCapture>>,
    memory: Option<Rc<dyn MemoryHost>>,
    thread_host: Option<Rc<dyn ThreadHost>>,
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
            live: LiveEventBus::new(NonZeroUsize::new(256).unwrap()),
            capture: None,
            memory: None,
            thread_host: None,
            web_search: None,
            mcp: McpRegistry::default(),
        }
    }

    pub fn with_unrestricted_executor(mut self, executor: E) -> Self {
        self.workspace.unrestricted = Some(Rc::new(executor));
        self
    }

    pub fn with_shell_capture(mut self, capture: ShellCapture) -> Result<Self> {
        let workspace = self
            .workspace
            .root()?
            .canonicalize()
            .map_err(Error::external)?;
        if capture.root().starts_with(&workspace) || workspace.starts_with(capture.root()) {
            return Err(Error::invalid(
                "shell capture and workspace paths must be disjoint",
            ));
        }
        self.capture = Some(Rc::new(capture));
        Ok(self)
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

    pub fn with_web_search(mut self, provider: Rc<dyn WebSearchProvider>) -> Self {
        self.web_search = Some(provider);
        self
    }

    pub fn with_mcp(mut self, name: String, client: Rc<dyn McpClient>) -> Self {
        self.mcp.insert(name, client);
        self
    }

    pub async fn bind_mcp_catalog(&mut self) -> Result<()> {
        let result = self.mcp.bind_catalog().await;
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
}

impl<E: Executor<Process: Send, PtyControl: Send> + 'static> ToolServices<E> {
    /// Register host extensions first so execute can snapshot the complete catalog.
    pub fn register_standard(&self, registrar: &mut Registrar) -> std::result::Result<(), String> {
        let workspace = Rc::new(Workspace {
            confined: self.workspace.confined.clone(),
            unrestricted: self.workspace.unrestricted.clone(),
        });
        let processes = Rc::new(Processes::default());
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
            capture: self.capture.clone(),
        }))?;
        registrar.system_tool(Rc::new(ArtifactTool {
            workspace: workspace.confined.clone(),
            storage: self.storage.clone(),
            blobs: self.blobs.clone(),
        }))?;
        registrar.system_tool(Rc::new(ViewTool {
            workspace: workspace.confined.clone(),
            storage: self.storage.clone(),
        }))?;
        registrar.system_tool(Rc::new(WebFetchTool))?;
        registrar.system_tool(Rc::new(WebSearchTool(self.web_search.clone())))?;
        registrar.system_tool(Rc::new(WatchTool(self.clock.clone())))?;
        for operation in [ThreadOperation::Read, ThreadOperation::Send] {
            registrar.system_tool(Rc::new(ThreadTool {
                operation,
                storage: self.storage.clone(),
                host: self.thread_host.clone(),
            }))?;
        }
        registrar.system_tool(Rc::new(DelegateTool {
            parent: self.storage.scope_id(),
            host: self.thread_host.clone(),
        }))?;
        registrar.system_tool(Rc::new(QuestionTool))?;
        TerminalTool {
            workspace,
            processes,
            live: self.live.clone(),
        }
        .register(registrar)?;
        crate::memory::register(registrar, self.memory.clone())?;
        self.mcp.register(registrar)?;
        ExecuteRegistration::new(self.storage.clone(), self.blobs.clone(), self.clock.clone())
            .register(registrar)
    }
}
