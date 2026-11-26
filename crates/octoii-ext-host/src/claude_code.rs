//! Optional external Claude Code driver. Process cancellation follows stream drop.
use futures_util::future::BoxFuture;
use octoii_ai::{
    catalogue::Model,
    driver::{Call, Connection, Driver},
    models::Provider,
    stream::{Event, Source},
    vocabulary::{
        Failure, FailureKind, InputContent, Item, Message, OutputContent, Request, Response,
        ResponseStatus,
    },
};
use octoii_core::extension::{Extension, Registrar};
use std::{path::PathBuf, sync::Arc};

pub struct ClaudeCodeExtension {
    pub program: PathBuf,
}
impl Extension for ClaudeCodeExtension {
    fn name(&self) -> &str {
        "claude-code"
    }
    fn title(&self) -> &str {
        "Claude Code"
    }
    fn description(&self) -> &str {
        "Use the host's signed-in Claude Code executable."
    }
    fn build(self: Box<Self>, registrar: &mut Registrar) -> Result<(), String> {
        registrar.provider(Provider::of(Arc::new(ClaudeCodeDriver {
            program: self.program,
        })))
    }
}
pub struct ClaudeCodeDriver {
    pub program: PathBuf,
}
impl Driver for ClaudeCodeDriver {
    fn id(&self) -> &'static str {
        "claude-code"
    }
    fn name(&self) -> &'static str {
        "Claude Code"
    }
    fn connection(&self) -> Connection {
        Connection::Agent { through: "claude" }
    }
    fn stream<'a>(
        &'a self,
        _: &'a Call,
        model: &'a Model,
        request: &'a Request,
    ) -> BoxFuture<'a, Result<Source, Failure>> {
        Box::pin(async move {
            let mut text = request.instructions.clone().unwrap_or_default();
            for item in &request.input {
                if let Item::Message(Message::User { content }) = item {
                    for part in content {
                        match part {
                            InputContent::InputText { text: part } => {
                                text.push('\n');
                                text.push_str(part);
                            }
                            _ => {
                                return Err(Failure::new(
                                    FailureKind::InvalidRequest,
                                    "Claude Code adapter requires text input",
                                ));
                            }
                        }
                    }
                }
            }
            let output = tokio::process::Command::new(&self.program)
                .args([
                    "--print",
                    "--output-format",
                    "json",
                    "--model",
                    &model.id,
                    &text,
                ])
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|e| Failure::new(FailureKind::Transport, e.to_string()))?;
            if !output.status.success() {
                return Err(Failure::new(
                    FailureKind::Server,
                    String::from_utf8_lossy(&output.stderr),
                ));
            }
            let value: serde_json::Value = serde_json::from_slice(&output.stdout)
                .map_err(|e| Failure::new(FailureKind::InvalidResponse, e.to_string()))?;
            let words = value["result"]
                .as_str()
                .ok_or_else(|| {
                    Failure::new(
                        FailureKind::InvalidResponse,
                        "Claude Code returned no result",
                    )
                })?
                .to_owned();
            let item = Item::Message(Message::Assistant {
                id: None,
                content: vec![OutputContent::OutputText {
                    text: words,
                    annotations: vec![],
                }],
                status: None,
                origin: None,
            });
            let response = Response {
                id: value["session_id"].as_str().unwrap_or("claude-code").into(),
                model: model.reference(),
                status: ResponseStatus::Completed,
                output: vec![item],
                usage: None,
                failure: None,
                incomplete: None,
                context_tokens: None,
            };
            Ok(Box::pin(futures_util::stream::iter([Ok(Event::Finished(response))])) as Source)
        })
    }
}
