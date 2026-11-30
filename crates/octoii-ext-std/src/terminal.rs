use std::rc::Rc;

use octoii_core::{
    agent::ViewMutation,
    extension::{Registrar, SessionCleanup, ThreadCleanup},
    stream::LiveEventBus,
    view::{ViewPayload, ViewTarget},
};
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::Effect,
};
use serde_json::{Value, json};
use siphon_durable::EffectId;
use siphon_sandbox::{Executor, PtySize};

use crate::tool_schema::{action, integer, native, text, variants};
use crate::{
    Result, args, effect_resource_id, present_view,
    process::{Processes, TerminalArgs, command_spec},
    with_result,
    workspace::Workspace,
};

pub(crate) struct TerminalTool<E: Executor<Process: Send>> {
    pub(crate) workspace: Rc<Workspace<E>>,
    pub(crate) processes: Rc<Processes<E::Process, E::PtyControl>>,
    pub(crate) live: LiveEventBus,
}
impl<E> Tool for TerminalTool<E>
where
    E: Executor<Process: Send, PtyControl: Send>,
{
    fn declaration(&self) -> ToolDeclaration {
        native(
            "shell.terminal",
            ToolExposure::NativeDefault,
            ToolInvocation::Script,
            "Open or manage a sandboxed terminal session.",
            variants(vec![
                action(
                    "open",
                    json!({ "command": text(), "cwd": text(), "rows": integer(), "cols": integer(), "title": text() }),
                    &[],
                ),
                action("status", json!({ "id": text() }), &["id"]),
                action(
                    "write",
                    json!({ "id": text(), "data": text() }),
                    &["id", "data"],
                ),
                action(
                    "resize",
                    json!({ "id": text(), "rows": integer(), "cols": integer() }),
                    &["id", "rows", "cols"],
                ),
                action("close", json!({ "id": text() }), &["id"]),
            ]),
        )
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        Ok(
            match args::<TerminalArgs>(arguments.clone()).map_err(|error| error.to_string())? {
                TerminalArgs::Open { command, cwd, .. } => Effect::Runs {
                    line: command.unwrap_or_else(|| "/bin/sh".into()),
                    cwd,
                },
                TerminalArgs::Status { .. } => Effect::Reads,
                TerminalArgs::Write { .. }
                | TerminalArgs::Resize { .. }
                | TerminalArgs::Close { .. } => Effect::Acts {
                    tool: "shell.terminal".into(),
                },
            },
        )
    }
    fn exec<'a>(
        &'a self,
        id: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = self.run(id, input, &mut output).await;
            Ok(with_result(output, result))
        })
    }
}

impl<E: Executor<Process: Send, PtyControl: Send> + 'static> TerminalTool<E> {
    pub(crate) fn register(self, registrar: &mut Registrar) -> std::result::Result<(), String> {
        let terminal = Rc::new(self);
        registrar.system_tool(terminal.clone())?;
        registrar.on_session_closed(terminal.clone());
        registrar.on_thread_deleted(terminal);
        Ok(())
    }
}
impl<E: Executor<Process: Send, PtyControl: Send>> TerminalTool<E> {
    async fn run(
        &self,
        id: EffectId,
        input: ToolEffectInput,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let arguments = input.call.arguments;
        let processes = &self.processes;
        match args(arguments)? {
            TerminalArgs::Open {
                command,
                cwd,
                rows,
                cols,
                title,
            } => {
                let terminal = effect_resource_id("terminal", id);
                let size = PtySize {
                    rows: rows.unwrap_or(24),
                    cols: cols.unwrap_or(80),
                };
                let spec = command_spec(self.workspace.root()?, cwd, command);
                let mut result = processes
                    .open_terminal(
                        self.workspace.executor(input.writes)?,
                        spec,
                        &terminal,
                        size,
                        &self.live,
                    )
                    .await?;
                let view = present_view(
                    output,
                    effect_resource_id("view", id),
                    title.unwrap_or_else(|| "Terminal".into()),
                    ViewPayload::Target(ViewTarget::Terminal { terminal }),
                );
                result["view_id"] = json!(view.id);
                Ok(result)
            }
            TerminalArgs::Status { id } => processes.terminal_status(&id).await,
            TerminalArgs::Write { id, data } => processes.terminal_write(&id, data).await,
            TerminalArgs::Resize { id, rows, cols } => {
                processes.terminal_resize(&id, PtySize { rows, cols }).await
            }
            TerminalArgs::Close { id } => {
                let mut result = processes.terminal_close(&id).await?;
                let suffix = id
                    .strip_prefix("terminal-")
                    .expect("runtime-issued terminal ID");
                let view_id = format!("view-{suffix}");
                result["view_id"] = json!(view_id);
                output.views.push(ViewMutation::Close(view_id));
                Ok(result)
            }
        }
    }
}
impl<E: Executor<Process: Send, PtyControl: Send>> ThreadCleanup for TerminalTool<E> {
    fn deleted<'a>(&'a self, _: &'a str) -> LocalFuture<'a, ()> {
        self.closed()
    }
}

impl<E: Executor<Process: Send, PtyControl: Send>> SessionCleanup for TerminalTool<E> {
    fn closed(&self) -> LocalFuture<'_, ()> {
        Box::pin(async move {
            self.processes
                .close_all()
                .await
                .map_err(|error| error.to_string())
        })
    }
}
