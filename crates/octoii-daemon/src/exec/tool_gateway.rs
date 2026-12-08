//! Agent-facing entry points for the resident's single tool catalog.

use octoii_core::{
    CallerPrincipal,
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation, ToolSource},
};
use serde_json::{Value, json};

use super::{
    Result,
    command_dispatch::{CommandSender, ExecRouter},
};

pub(crate) fn declarations() -> Vec<ToolDeclaration> {
    vec![
        declaration(
            "search_tools",
            "Find authorized tools and their input schemas before calling them from CodeMode.",
            json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}),
            json!({"type":"array","items":{"type":"object"}}),
        ),
        declaration(
            "execute",
            "Run bounded JavaScript with the tools discovered by search_tools. Call the full names under tools, for example tools.proc.read. A blocked call returns its approval ticket and can resume after approval.",
            json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"],"additionalProperties":false}),
            json!({"type":"object"}),
        ),
    ]
}

fn declaration(
    name: &str,
    description: &str,
    input_schema: Value,
    output_schema: Value,
) -> ToolDeclaration {
    ToolDeclaration {
        name: name.into(),
        description: description.into(),
        input_schema,
        output_schema,
        exposure: ToolExposure::Platform,
        invocation: ToolInvocation::Direct,
        source: ToolSource::Native,
    }
}

#[derive(Clone)]
pub(crate) struct ToolGateway {
    router: ExecRouter,
}

impl ToolGateway {
    pub(super) fn new(sender: Option<CommandSender>, caller: CallerPrincipal) -> Self {
        Self {
            router: ExecRouter::new(sender, caller),
        }
    }

    pub(crate) async fn execute(&self, code: &str) -> Result<Value> {
        self.router.execute(code.to_owned()).await
    }

    pub(crate) async fn search(&self, query: &str) -> Result<Value> {
        self.router.search(query.to_owned()).await
    }

    #[cfg(test)]
    pub(crate) async fn dispatch_proc_tool(
        &self,
        function: &str,
        args: &str,
    ) -> Result<octoii_protocol::syscall::SyscallReply> {
        self.router
            .builtin(function.to_owned(), args.to_owned())
            .await
    }
}
