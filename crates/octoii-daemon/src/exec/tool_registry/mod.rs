//! One catalog and invocation path shared by CodeMode, native callers, and MCP.

mod builtin;

use std::collections::{BTreeMap, BTreeSet};

use octoii_core::secrets::Redacted;
use octoii_core::{
    CallerPrincipal, Capability, GateError, Operation, SessionId, WorkspaceRegistration,
};
use octoii_protocol::{
    config::McpServer,
    rpc::SidecarTarget,
    syscall::SyscallReply,
    tools::{
        CallerMask, McpServerId, ToolDescriptor, ToolId, ToolRequest, ToolResponse, ToolSource,
    },
};
use serde_json::{Value, json};

use crate::{
    config::{ActionOrigin, ActiveActions},
    kernel_auth::config_policy::{ApprovedTool, ConfigPolicy, with_approved_tool},
    mcp::{ManagedScope, McpContext, McpTarget},
    store::codemode::{RecordedCall, call_arguments_fit},
};

use super::{ProcManager, Result, command_dispatch, host_error};

const MAX_TOOLS: usize = 256;
const MAX_DESCRIPTOR_BYTES: usize = 12 * 1024;
const MAX_SEARCH_JSON: usize = 20_000;

#[derive(Clone, Debug)]
pub(super) struct Catalog {
    tools: BTreeMap<ToolId, ToolDescriptor>,
    remote_names: BTreeMap<ToolId, String>,
    configuration: Option<[u8; 32]>,
}

impl Catalog {
    pub(super) fn builtins(caller: &CallerPrincipal) -> Self {
        Self {
            tools: builtin::descriptors()
                .into_iter()
                .filter(|descriptor| visible(caller, descriptor))
                .map(|descriptor| (descriptor.id.clone(), descriptor))
                .collect(),
            remote_names: BTreeMap::new(),
            configuration: None,
        }
    }
    pub(super) fn digest(&self) -> Result<[u8; 32]> {
        let bytes = serde_json::to_vec(&(self.configuration, &self.tools, &self.remote_names))
            .map_err(host_error)?;
        Ok(blake3::derive_key("octoii/v1/code-mode-catalog", &bytes))
    }

    pub(super) fn functions(&self) -> Vec<&str> {
        self.tools.keys().map(ToolId::as_str).collect()
    }

    pub(super) fn search(&self, query: &str, limit: usize) -> Vec<&ToolDescriptor> {
        let query = query.to_ascii_lowercase();
        let mut remaining = MAX_SEARCH_JSON;
        self.tools
            .values()
            .filter(|tool| {
                query.split_whitespace().all(|term| {
                    tool.id.as_str().contains(term)
                        || tool.title.to_ascii_lowercase().contains(term)
                        || tool.description.to_ascii_lowercase().contains(term)
                })
            })
            .filter(|tool| {
                let len = serde_json::to_vec(tool).map_or(usize::MAX, |json| json.len() + 1);
                if len > remaining {
                    return false;
                }
                remaining -= len;
                true
            })
            .take(limit)
            .collect()
    }
}

impl octoii_script::Search for Catalog {
    fn search(&self, query: &str, limit: usize) -> String {
        serde_json::to_string(&self.search(query, limit)).unwrap_or_else(|_| "[]".into())
    }
}

pub(super) struct Scope {
    session: Option<SessionId>,
    workspace: Option<WorkspaceRegistration>,
}

pub(super) enum ToolValue {
    Builtin(Box<SyscallReply>),
    Mcp(Value),
}

impl ToolValue {
    pub(super) fn into_json(self) -> Result<Value> {
        match self {
            Self::Builtin(reply) => match *reply {
                SyscallReply::OrchestrationSpawned(value) => serde_json::to_value(value),
                SyscallReply::MailboxSent(value) => serde_json::to_value(value),
                SyscallReply::MailboxRead(value) => serde_json::to_value(value),
                SyscallReply::OrchestrationStopped(value) => serde_json::to_value(value),
                SyscallReply::SessionSearch(value) => serde_json::to_value(value),
                reply => serde_json::to_value(reply),
            }
            .map_err(host_error),
            Self::Mcp(value) => Ok(value),
        }
    }
}

impl ProcManager {
    pub(super) fn tool_scope(
        &self,
        caller: &CallerPrincipal,
        session: Option<SessionId>,
    ) -> Result<Scope> {
        let exact = caller.proc_claims().map(|claims| claims.session);
        if exact.is_some() && session.is_some() && session != exact {
            return Err(GateError::Unauthorized.into());
        }
        let session = session.or(exact);
        let workspace = session
            .map(|id| self.state.policy_workspace(id))
            .transpose()?;
        if exact.is_some() {
            command_dispatch::check_owner(self, caller)?;
        } else if !caller.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        Ok(Scope { session, workspace })
    }

    pub(super) fn check_tool_scope(&self, caller: &CallerPrincipal, scope: &Scope) -> Result<()> {
        let current = self.tool_scope(caller, scope.session)?;
        if current.workspace != scope.workspace {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
    }

    pub(super) async fn active_tool_actions(&self, scope: &Scope) -> Result<ActiveActions> {
        let workspace = scope.workspace.as_ref().map(|scope| scope.id);
        let result = self
            .state
            .config
            .active_actions(&self.kernel, &self.store, scope.workspace.as_ref())
            .await;
        match &result {
            Ok(actions) => self.mcp.invalidate_stale(workspace, actions.digest),
            Err(_) => self.mcp.invalidate(workspace),
        }
        result
    }

    pub(super) async fn tool_catalog(
        &self,
        caller: &CallerPrincipal,
        session: Option<SessionId>,
    ) -> Result<Catalog> {
        let scope = self.tool_scope(caller, session)?;
        if let Some(workspace) = &scope.workspace {
            self.state.ensure_policy_workspace(workspace).await?;
        }
        let mut catalog = Catalog::builtins(caller);
        if self.authorize_mcp(caller, &scope).is_ok()
            && let Ok(actions) = self.active_tool_actions(&scope).await
        {
            let context = mcp_context(caller, &scope, actions.digest)?;
            if actions
                .mcp
                .values()
                .any(|action| action.declaration.enabled())
            {
                catalog.configuration = Some(actions.digest);
            }
            let inventory = futures_util::future::join_all(
                actions
                    .mcp
                    .iter()
                    .filter(|(_, action)| action.declaration.enabled())
                    .map(|(id, action)| {
                        let scope = &scope;
                        async move {
                            let target =
                                mcp_target(id, &action.declaration, action.origin, scope, caller);
                            (id, self.mcp.list(target, context).await)
                        }
                    }),
            )
            .await;
            let mut duplicate = BTreeSet::new();
            for (server, found) in inventory {
                for tool in found.unwrap_or_default() {
                    let Some((descriptor, raw)) = mcp_descriptor(server, tool) else {
                        continue;
                    };
                    let id = descriptor.id.clone();
                    if catalog.tools.contains_key(&id) {
                        catalog.tools.remove(&id);
                        catalog.remote_names.remove(&id);
                        duplicate.insert(id);
                    } else if !duplicate.contains(&id) && catalog.tools.len() < MAX_TOOLS {
                        catalog.remote_names.insert(id.clone(), raw);
                        catalog.tools.insert(id, descriptor);
                    }
                }
            }
            self.check_tool_scope(caller, &scope)?;
            if self.active_tool_actions(&scope).await?.digest != actions.digest {
                return Err(GateError::StaleWorkspace.into());
            }
        }
        self.check_tool_scope(caller, &scope)?;
        Ok(catalog)
    }

    pub(super) async fn invoke_registered(
        &self,
        caller: &CallerPrincipal,
        session: Option<SessionId>,
        catalog: &Catalog,
        tool: &ToolId,
        arguments: &str,
        approval: Option<ApprovedTool>,
    ) -> Result<ToolValue> {
        let scope = self.tool_scope(caller, session)?;
        let descriptor = catalog.tools.get(tool).ok_or(GateError::Unauthorized)?;
        if !visible(caller, descriptor) || !call_arguments_fit(tool.as_str(), arguments.len()) {
            return Err(GateError::Unauthorized.into());
        }
        with_approved_tool(approval, async {
            match &descriptor.source {
                ToolSource::Builtin => {
                    let syscall = builtin::to_syscall(tool.as_str(), arguments, scope.session)?;
                    Box::pin(command_dispatch::call(self, caller, syscall))
                        .await
                        .map(Box::new)
                        .map(ToolValue::Builtin)
                }
                ToolSource::Mcp(server) => {
                    self.authorize_mcp(caller, &scope)?;
                    let actions = self.active_tool_actions(&scope).await?;
                    if catalog.configuration != Some(actions.digest) {
                        return Err(GateError::StaleWorkspace.into());
                    }
                    let server_action = actions
                        .mcp
                        .get(server)
                        .filter(|action| action.declaration.enabled())
                        .ok_or(GateError::Unauthorized)?;
                    let name = catalog
                        .remote_names
                        .get(tool)
                        .ok_or(GateError::Unauthorized)?;
                    let args = parse_arguments(arguments)?;
                    let mut paths = Vec::new();
                    string_arguments(&args, &mut paths);
                    self.check_tool_scope(caller, &scope)?;
                    self.authorize_mcp(caller, &scope)?;
                    ConfigPolicy::new(actions.policy.clone(), None)
                        .check_tool(tool.as_str(), &paths)?;
                    let context = mcp_context(caller, &scope, actions.digest)?;
                    let target = mcp_target(
                        server,
                        &server_action.declaration,
                        server_action.origin,
                        &scope,
                        caller,
                    );
                    let result = self
                        .mcp
                        .call(target, context, name, args)
                        .await
                        .map_err(host_error)?;
                    self.check_tool_scope(caller, &scope)?;
                    self.authorize_mcp(caller, &scope)?;
                    if self.active_tool_actions(&scope).await?.digest != actions.digest {
                        return Err(GateError::StaleWorkspace.into());
                    }
                    Ok(ToolValue::Mcp(result))
                }
            }
        })
        .await
    }

    pub(super) async fn tool_policy_fence(
        &self,
        caller: &CallerPrincipal,
        session: SessionId,
        call: &RecordedCall,
    ) -> Result<([[u8; 32]; 2], [u8; 32])> {
        use octoii_protocol::syscall::Syscall;

        let scope = self.tool_scope(caller, Some(session))?;
        let policies = if call.function.starts_with("mcp.") {
            let actions = self.active_tool_actions(&scope).await?;
            [ConfigPolicy::new(actions.policy, None).digest()?; 2]
        } else {
            let syscall = builtin::to_syscall(&call.function, &call.arguments, Some(session))?;
            let destination = match &syscall {
                Syscall::MailboxSend(_)
                | Syscall::OrchestrationStop(_)
                | Syscall::MailboxRead(_) => self.tool_endpoint(caller, syscall)?,
                _ => None,
            };
            let destination = destination
                .map(|target| self.kernel.proc(target))
                .transpose()?;
            let workspace = destination
                .map(|record| self.state.policy_workspace(record.session_id))
                .transpose()?;
            if let Some(workspace) = &workspace {
                self.state.ensure_policy_workspace(workspace).await?;
            }
            self.check_tool_scope(caller, &scope)?;
            let source = self.tool_policy(&scope)?.digest()?;
            let target = workspace
                .as_ref()
                .map(|workspace| self.state.workspace_policy(workspace)?.digest())
                .transpose()?;
            [source, target.unwrap_or(source)]
        };
        let bytes = postcard::to_stdvec(&policies).map_err(host_error)?;
        let fence = blake3::derive_key("octoii/v1/tool-policy-fence", &bytes);
        Ok((policies, fence))
    }

    fn tool_endpoint(
        &self,
        caller: &CallerPrincipal,
        syscall: octoii_protocol::syscall::Syscall,
    ) -> Result<Option<octoii_core::ProcInstance>> {
        use octoii_protocol::syscall::Syscall;

        let now = self.now();
        Ok(match syscall {
            Syscall::MailboxRead(request) => Some(self.state.resolve_orchestration_target(
                caller,
                &request.target,
                Operation::ReadProc,
                now,
            )?),
            Syscall::OrchestrationStop(request) => Some(self.state.resolve_orchestration_target(
                caller,
                &request.target,
                Operation::KillProc,
                now,
            )?),
            Syscall::MailboxSend(request) => Some(self.state.resolve_mailbox_target(
                caller,
                &request.target,
                now,
            )?),
            Syscall::OrchestrationSpawn { request, .. } => {
                self.state
                    .orchestration_source(caller, &request.context, now)?
            }
            _ => None,
        })
    }

    pub(super) fn tool_target_digest(
        &self,
        caller: &CallerPrincipal,
        session: SessionId,
        call: &RecordedCall,
    ) -> Result<[u8; 32]> {
        let scope = self.tool_scope(caller, Some(session))?;
        let target = if call.function.starts_with("mcp.") {
            None
        } else {
            self.tool_endpoint(
                caller,
                builtin::to_syscall(&call.function, &call.arguments, Some(session))?,
            )?
        };
        let endpoint = target
            .map(|target| {
                let record = self.kernel.proc(target)?;
                let workspace = self.state.policy_workspace(record.session_id)?;
                Ok::<_, crate::error::DaemonError>((target, record.session_id, workspace))
            })
            .transpose()?;
        let bytes = postcard::to_stdvec(&(
            self.kernel.host(),
            scope.session,
            &scope.workspace,
            endpoint,
            call,
        ))
        .map_err(host_error)?;
        Ok(blake3::derive_key("octoii/v1/tool-target", &bytes))
    }

    fn tool_policy(&self, scope: &Scope) -> Result<ConfigPolicy> {
        match &scope.workspace {
            Some(workspace) => self.state.workspace_policy(workspace),
            None => self.state.config.policies(None),
        }
    }

    fn authorize_mcp(&self, caller: &CallerPrincipal, scope: &Scope) -> Result<()> {
        if caller.is_human() {
            return Ok(());
        }
        let session = scope.session.ok_or(GateError::UnknownSession)?;
        self.kernel
            .authorize(caller, Operation::InvokeMcp(session), self.now())?;
        Ok(())
    }

    pub(super) async fn tool_request(
        &self,
        caller: &CallerPrincipal,
        request: ToolRequest,
    ) -> Result<ToolResponse> {
        let value = match request {
            ToolRequest::Search { session, query } => {
                if query.len() > 1024 {
                    return Err(invalid_arguments());
                }
                let catalog = self.tool_catalog(caller, session).await?;
                serde_json::to_value(catalog.search(&query, 20)).map_err(host_error)?
            }
            ToolRequest::Run {
                session,
                tool,
                arguments_json,
            } => {
                if let Some(claims) = caller.proc_claims() {
                    if session.is_some_and(|requested| requested != claims.session)
                        || !call_arguments_fit(tool.as_str(), arguments_json.len())
                    {
                        return Err(GateError::Unauthorized.into());
                    }
                    let arguments = parse_arguments(&arguments_json)?;
                    let method = tool
                        .as_str()
                        .split('.')
                        .map(|part| format!("[{}]", json!(part)))
                        .collect::<String>();
                    let json_arguments = json!(arguments.to_string());
                    let code = format!("return await tools{method}(JSON.parse({json_arguments}));");
                    let result = Box::pin(self.execute_tool_call_code(caller, code)).await?;
                    let json = result.get("value").unwrap_or(&result).to_string();
                    return Ok(ToolResponse { json });
                }
                let catalog = self.tool_catalog(caller, session).await?;
                self.invoke_registered(caller, session, &catalog, &tool, &arguments_json, None)
                    .await?
                    .into_json()?
            }
            ToolRequest::McpList { workspace } => {
                let workspace = self.config_scope(caller, workspace)?;
                let scope = Scope {
                    session: None,
                    workspace,
                };
                let actions = self.active_tool_actions(&scope).await?;
                let snapshot = self
                    .state
                    .config
                    .check(&self.kernel, &self.store, scope.workspace.as_ref())
                    .await?;
                json!({
                    "servers": actions.mcp.iter().map(|(id, action)| json!({
                        "id": id, "origin": action.origin, "enabled": action.declaration.enabled()
                    })).collect::<Vec<_>>(),
                    "review_digest": snapshot.pending.map(|review| hex::encode(review.digest)),
                })
            }
            ToolRequest::McpSecret {
                workspace,
                server,
                reference,
                value,
            } => {
                let workspace = self.config_scope(caller, workspace)?;
                self.state.ensure_writer()?;
                let scope = Scope {
                    session: None,
                    workspace,
                };
                let actions = self.active_tool_actions(&scope).await?;
                let action = actions.mcp.get(&server).ok_or(GateError::Unauthorized)?;
                let target =
                    mcp_target(&server, &action.declaration, action.origin, &scope, caller);
                match value {
                    Some(secret) => {
                        if secret.0.is_empty() || secret.0.len() > 4096 {
                            return Err(invalid_arguments());
                        }
                        self.mcp
                            .put_secret(
                                target,
                                &reference,
                                Redacted::new(secret.0.as_bytes().to_vec()),
                            )
                            .await
                            .map_err(host_error)?;
                    }
                    None => self
                        .mcp
                        .remove_secret(target, &reference)
                        .await
                        .map_err(host_error)?,
                }
                self.mcp
                    .invalidate(scope.workspace.as_ref().map(|scope| scope.id));
                Value::Null
            }
        };
        Ok(ToolResponse {
            json: value.to_string(),
        })
    }

    pub(super) fn parse_tool_call(call: &RecordedCall) -> Result<ToolId> {
        call.function.parse().map_err(|_| invalid_arguments())
    }
}

fn mcp_context(
    caller: &CallerPrincipal,
    scope: &Scope,
    configuration: [u8; 32],
) -> Result<McpContext> {
    let identity = caller
        .proc_claims()
        .map(|claims| (claims.instance, claims.session, &claims.capabilities));
    let bytes = postcard::to_stdvec(&(scope.session, identity)).map_err(host_error)?;
    Ok(McpContext {
        caller: blake3::derive_key("octoii/v1/mcp-caller", &bytes),
        configuration,
    })
}

fn mcp_target<'a>(
    id: &'a McpServerId,
    spec: &'a McpServer,
    origin: ActionOrigin,
    scope: &'a Scope,
    caller: &CallerPrincipal,
) -> McpTarget<'a> {
    McpTarget {
        id,
        spec,
        origin: scope
            .workspace
            .as_ref()
            .filter(|_| origin == ActionOrigin::Workspace)
            .map(|workspace| workspace.id),
        workspace: scope.workspace.as_ref(),
        managed: (origin == ActionOrigin::Managed).then(|| ManagedScope {
            session: scope.session,
            target: caller
                .proc_claims()
                .map_or(SidecarTarget::Operator(scope.session), |claims| {
                    SidecarTarget::Proc(claims.instance)
                }),
        }),
    }
}

fn mcp_descriptor(
    server: &McpServerId,
    tool: crate::mcp::McpTool,
) -> Option<(ToolDescriptor, String)> {
    let name = tool.name;
    let descriptor = ToolDescriptor {
        id: format!("mcp.{server}.{}", name.to_ascii_lowercase())
            .parse()
            .ok()?,
        title: tool.title.unwrap_or_else(|| name.clone()),
        description: tool.description.unwrap_or_default(),
        source: ToolSource::Mcp(server.clone()),
        callers: CallerMask::HUMAN | CallerMask::AGENT,
        required_caps: [Capability::InvokeMcp].into(),
        input_schema: tool.input_schema,
        output_schema: tool.output_schema.unwrap_or_else(|| json!({})),
    };
    (serde_json::to_vec(&descriptor).ok()?.len() <= MAX_DESCRIPTOR_BYTES)
        .then_some((descriptor, name))
}

fn visible(caller: &CallerPrincipal, tool: &ToolDescriptor) -> bool {
    if let Some(claims) = caller.proc_claims() {
        tool.callers.contains(CallerMask::AGENT)
            && tool.required_caps.is_subset(&claims.capabilities)
    } else {
        caller.is_human() && tool.callers.contains(CallerMask::HUMAN)
    }
}

fn parse_arguments(raw: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(raw).map_err(|_| invalid_arguments())?;
    if !value.is_object() {
        return Err(invalid_arguments());
    }
    Ok(value)
}

fn string_arguments<'a>(value: &'a Value, strings: &mut Vec<&'a str>) {
    match value {
        Value::String(value) => strings.push(value),
        Value::Array(values) => {
            for value in values {
                string_arguments(value, strings);
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                string_arguments(value, strings);
            }
        }
        _ => {}
    }
}

fn invalid_arguments() -> crate::error::DaemonError {
    GateError::InvalidRequest("invalid tool arguments".into()).into()
}
