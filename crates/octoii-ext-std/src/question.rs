use octoii_core::proc_kernel::DispatchId;
use octoii_core::tool_contract::{ChoiceOption, ToolWait};
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::Effect,
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tool_schema::{array, native, object, text};
use crate::{Error, Result, args, with_result};

pub(crate) struct QuestionTool;
impl Tool for QuestionTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        let option = object(
            json!({
                "id": text(),
                "label": text(),
                "description": text()
            }),
            &["id", "label"],
        );
        native(
            "thread.ask",
            ToolExposure::Platform,
            ToolInvocation::Script,
            "Ask the user for a response or structured choice before continuing.",
            object(
                json!({
                    "prompt": text(),
                    "options": array(option),
                    "multi_select": { "type": "boolean", "default": false },
                    "allow_custom": { "type": "boolean", "default": true }
                }),
                &["prompt"],
            ),
        )
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Calls)
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = question(input.call.arguments, &mut output);
            Ok(with_result(output, result))
        })
    }
}

fn default_true() -> bool {
    true
}

fn question(arguments: Value, output: &mut ToolEffectOutput) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Question {
        prompt: String,
        #[serde(default)]
        options: Vec<ChoiceOption>,
        #[serde(default)]
        multi_select: bool,
        #[serde(default = "default_true")]
        allow_custom: bool,
    }

    let input: Question = args(arguments)?;
    if input.prompt.trim().is_empty() || input.prompt.len() > 8_192 {
        return Err(Error::invalid(
            "question must be nonempty and at most 8 KiB",
        ));
    }
    if input.options.len() > 12 {
        return Err(Error::invalid("question supports at most 12 options"));
    }
    output.wait = Some(ToolWait::Question {
        prompt: input.prompt,
        options: input.options,
        multi_select: input.multi_select,
        allow_custom: input.allow_custom,
    });
    Ok(Value::Null)
}
