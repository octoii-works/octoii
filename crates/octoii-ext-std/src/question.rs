use octoii_core::agent::ToolWait;
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::Effect,
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;

use crate::tool_schema::{native, object, text};
use crate::{Error, Result, args, with_result};

pub(crate) struct QuestionTool;
impl Tool for QuestionTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "thread.ask",
            ToolExposure::Platform,
            ToolInvocation::Script,
            "Ask the user for a response before continuing.",
            object(json!({ "prompt": text() }), &["prompt"]),
        )
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Calls)
    }
    fn exec<'a>(
        &'a self,
        _: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = question(input.call.arguments, &mut output);
            Ok(with_result(output, result))
        })
    }
}

fn question(arguments: Value, output: &mut ToolEffectOutput) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Question {
        prompt: String,
    }

    let input: Question = args(arguments)?;
    if input.prompt.trim().is_empty() || input.prompt.len() > 8_192 {
        return Err(Error::invalid(
            "question must be nonempty and at most 8 KiB",
        ));
    }
    output.wait = Some(ToolWait::Question {
        prompt: input.prompt,
    });
    Ok(Value::Null)
}
