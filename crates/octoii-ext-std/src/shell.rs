use std::rc::Rc;

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::Effect,
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use octoii_sandbox::Executor;
use serde_json::{Value, json};

use crate::tool_schema::{action, integer, native, text, variants};
use crate::{
    Result, args,
    process::{Processes, ShellArgs},
    tool_result,
    workspace::Workspace,
};

pub(crate) struct ShellTool<E: Executor<Process: Send>> {
    pub(crate) workspace: Rc<Workspace<E>>,
    pub(crate) processes: Rc<Processes<E>>,
}
impl<E> Tool for ShellTool<E>
where
    E: Executor<Process: Send, PtyControl: Send> + 'static,
{
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Workspace
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "shell.process",
            ToolExposure::NativeDefault,
            ToolInvocation::Both,
            "Run a sandboxed shell command. A timed-out process can be queried or cancelled by ID. Captured stdout and stderr have independent byte cursors.",
            variants(vec![
                action(
                    "run",
                    json!({ "command": text(), "cwd": text(), "timeout_ms": integer() }),
                    &["command"],
                ),
                action("status", shell_cursor(), &["id"]),
                action("cancel", shell_cursor(), &["id"]),
            ]),
        )
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        Ok(
            match args::<ShellArgs>(arguments.clone()).map_err(|error| error.to_string())? {
                ShellArgs::Run { command, cwd, .. } => Effect::Runs { line: command, cwd },
                ShellArgs::Status { .. } => Effect::Reads,
                ShellArgs::Cancel { .. } => Effect::Acts {
                    tool: "shell.process".into(),
                },
            },
        )
    }
    fn exec<'a>(
        &'a self,
        id: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let result: Result<Value> = async {
                self.processes
                    .shell(
                        self.workspace.root()?,
                        id,
                        &input.call.id,
                        input.writes,
                        input.call.arguments,
                    )
                    .await
            }
            .await;
            Ok(tool_result(result))
        })
    }
}

fn shell_cursor() -> Value {
    json!({ "id": text(), "stdout_offset": integer(), "stderr_offset": integer() })
}
