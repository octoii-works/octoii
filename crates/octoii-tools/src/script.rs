use octoii_core::declarations::{Exposure, search};
use octoii_core::schema::Audience;
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_sandbox::Executor;

use crate::{Error, Result, Session, Storage, admit, args};

const MAX_STEPS: usize = 32;
const MAX_OUTPUT: usize = 512 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Call { tool: String, arguments: Value },
    Search { query: String, limit: Option<usize> },
}

impl<E: Executor<Process: Send, Pty: Send>, S: Storage> Session<'_, E, S> {
    pub(super) async fn execute(&mut self, arguments: Value) -> Result<Value> {
        let script: Script = args(arguments)?;
        if !(1..=MAX_STEPS).contains(&script.steps.len()) {
            return Err(Error::invalid("execute requires between 1 and 32 steps"));
        }
        for step in &script.steps {
            match step {
                Step::Call { tool, arguments } => {
                    admit(self.audience, Exposure::Script, tool, arguments)?;
                }
                Step::Search { .. } if self.audience == Audience::Explorer => {
                    return Err(Error::Denied("Explorer cannot search MCP tools".to_owned()));
                }
                Step::Search { .. } => {}
            }
        }
        let mut results = Vec::new();
        let mut output_bytes = 0;
        for (index, step) in script.steps.into_iter().enumerate() {
            let result = async {
                match step {
                    Step::Call { tool, arguments } => {
                        let arguments = resolve_references(arguments, &results)?;
                        self.scripted(&tool, arguments, index + 1).await
                    }
                    Step::Search { query, limit } => {
                        let catalog = self.runtime.mcp_declarations();
                        let limit = limit.unwrap_or(10).min(50);
                        Ok(json!(search(catalog, &query, Some(limit))))
                    }
                }
            }
            .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    self.output.is_error = true;
                    return Ok(
                        json!({ "results": results, "step": index, "error": error.to_string() }),
                    );
                }
            };
            output_bytes += serde_json::to_vec(&result)?.len();
            if output_bytes > MAX_OUTPUT {
                self.output.is_error = true;
                return Ok(json!({
                    "results": results,
                    "step": index,
                    "step_completed": true,
                    "error": "execute results exceed 512 KiB",
                }));
            }
            results.push(result);
        }
        Ok(json!({ "results": results }))
    }
}

fn resolve_references(value: Value, results: &[Value]) -> Result<Value> {
    let bytes = serde_json::to_vec(&value)?.len();
    let mut budget = MAX_OUTPUT
        .checked_sub(bytes)
        .ok_or_else(|| Error::invalid("execute arguments exceed 512 KiB"))?;
    resolve(value, results, &mut budget)
}

fn resolve(value: Value, results: &[Value], budget: &mut usize) -> Result<Value> {
    match value {
        Value::Object(mut object) if object.len() == 1 && object.contains_key("$ref") => {
            let reference = object
                .remove("$ref")
                .and_then(|value| value.as_str().map(str::to_owned))
                .ok_or_else(|| Error::invalid("execute reference must be a string"))?;
            let (index, path) = reference.split_once('#').unwrap_or((&reference, ""));
            let index = index.parse::<usize>().map_err(Error::external)?;
            let value = results
                .get(index)
                .and_then(|result| result.pointer(path))
                .ok_or_else(|| {
                    Error::invalid("execute reference does not name an earlier result")
                })?;
            let bytes = serde_json::to_vec(value)?.len();
            *budget = budget
                .checked_sub(bytes)
                .ok_or_else(|| Error::invalid("execute reference expansion exceeds 512 KiB"))?;
            Ok(value.clone())
        }
        Value::Object(object) => object
            .into_iter()
            .map(|(key, value)| Ok((key, resolve(value, results, budget)?)))
            .collect::<Result<_>>()
            .map(Value::Object),
        Value::Array(values) => values
            .into_iter()
            .map(|value| resolve(value, results, budget))
            .collect::<Result<_>>()
            .map(Value::Array),
        value => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_references_only_completed_results() {
        let results = [json!({ "files": ["x", "y"] }), json!({ "status": "done" })];
        let input = json!({ "path": {"$ref": "0#/files/1"}, "options": [{"$ref": "1"}] });
        let output = resolve_references(input, &results).unwrap();
        assert_eq!(
            output,
            json!({ "path": "y", "options": [{"status": "done"}] })
        );
        assert!(resolve_references(json!({ "$ref": "2#/path" }), &results).is_err());
    }
}
