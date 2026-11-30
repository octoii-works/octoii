use octoii_core::declarations::{ToolDeclaration, ToolExposure, ToolInvocation, ToolSource};
use serde_json::{Value, json};

pub(crate) fn native(
    name: &str,
    exposure: ToolExposure,
    invocation: ToolInvocation,
    description: &str,
    input_schema: Value,
) -> ToolDeclaration {
    ToolDeclaration {
        name: name.into(),
        description: description.into(),
        exposure,
        invocation,
        source: ToolSource::Native,
        input_schema,
        output_schema: json!({}),
    }
}

pub(crate) fn text() -> Value {
    json!({ "type": "string" })
}

pub(crate) fn integer() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

pub(crate) fn object(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
}

pub(crate) fn action(name: &str, properties: Value, required: &[&str]) -> Value {
    tagged("action", name, properties, required)
}

pub(crate) fn tagged(tag: &str, name: &str, mut properties: Value, required: &[&str]) -> Value {
    properties[tag] = json!({ "const": name });
    let mut required = required.to_vec();
    required.push(tag);
    object(properties, &required)
}

pub(crate) fn variants(options: Vec<Value>) -> Value {
    // Both provider request formats require a top-level object schema.
    json!({ "type": "object", "oneOf": options })
}

pub(crate) fn array(items: Value) -> Value {
    json!({ "type": "array", "items": items })
}
