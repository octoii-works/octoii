use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MCP_BUDGET_BYTES: usize = 8 * 1024;
pub const SECRET_REF_FORMAT: &str = "secret-ref";
const SCRIPT_ACCESS: &str = "Tool paths are nested properties. To call a tool found by search(), use name.split('.').reduce((object, part) => object[part], tools)(args).\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    Platform,
    NativeDefault,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCaller {
    OctoiiNative,
    ExternalHarness,
}

impl From<&crate::driver::DriverBinding> for ToolCaller {
    fn from(binding: &crate::driver::DriverBinding) -> Self {
        match binding {
            crate::driver::DriverBinding::OctoiiNative => Self::OctoiiNative,
            crate::driver::DriverBinding::External { .. } => Self::ExternalHarness,
        }
    }
}

impl ToolExposure {
    pub fn admits(self, caller: ToolCaller) -> bool {
        self == Self::Platform || caller == ToolCaller::OctoiiNative
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolInvocation {
    Both,
    Direct,
    Script,
    Host,
}

impl ToolInvocation {
    pub fn permits(self, invocation: crate::tool_contract::Invocation) -> bool {
        use crate::tool_contract::Invocation;
        matches!(
            (self, invocation),
            (Self::Both | Self::Direct, Invocation::Direct)
                | (Self::Both | Self::Script, Invocation::Script)
                | (Self::Host, Invocation::Host)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
    Native,
    Mcp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDeclaration {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
    pub exposure: ToolExposure,
    pub invocation: ToolInvocation,
    pub source: ToolSource,
}

pub fn script_tools(tools: &[ToolDeclaration]) -> String {
    let mut native = Vec::new();
    let mut mcp = Vec::new();
    for tool in tools.iter().filter(|tool| {
        tool.invocation
            .permits(crate::tool_contract::Invocation::Script)
    }) {
        match tool.source {
            ToolSource::Native => native.push(tool),
            ToolSource::Mcp => mcp.push(tool),
        }
    }
    let mut generator = Generator::default();
    let native = generator.render_tools(native);
    let mcp_names = mcp
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<BTreeSet<_>>();
    let mut mcp_generator = generator.clone();
    let mcp = mcp_generator.render_tools(mcp);
    let mcp_aliases = mcp_generator.render_new_aliases(&generator);
    let aliases = generator.render_new_aliases(&Generator::default());
    if mcp.len() + mcp_aliases.len() <= MCP_BUDGET_BYTES {
        format!("<script_tools>\n{SCRIPT_ACCESS}{aliases}{mcp_aliases}{native}{mcp}</script_tools>")
    } else {
        let index = render_overflow(mcp_names);
        format!("<script_tools>\n{SCRIPT_ACCESS}{aliases}{native}{index}</script_tools>")
    }
}

pub fn script_signature(tool: &ToolDeclaration) -> String {
    let mut generator = Generator::default();
    let signature = generator.render_tools(vec![tool]);
    format!(
        "{}{signature}",
        generator.render_new_aliases(&Generator::default())
    )
    .trim_end()
    .to_owned()
}

pub fn search<'a>(
    tools: &'a [ToolDeclaration],
    query: &str,
    limit: Option<usize>,
) -> Vec<&'a ToolDeclaration> {
    let query = query.to_lowercase();
    let mut matches = tools
        .iter()
        .filter(|tool| {
            tool.invocation
                .permits(crate::tool_contract::Invocation::Script)
        })
        .filter_map(|tool| {
            let name = tool.name.to_lowercase();
            let rank = if name == query {
                0
            } else if name.contains(&query) {
                1
            } else if tool.description.to_lowercase().contains(&query) {
                2
            } else {
                return None;
            };
            Some((rank, tool))
        })
        .collect::<Vec<_>>();
    matches.sort_unstable_by(|(left_rank, left), (right_rank, right)| {
        (left_rank, &left.name).cmp(&(right_rank, &right.name))
    });
    matches
        .into_iter()
        .take(limit.unwrap_or(10))
        .map(|(_, tool)| tool)
        .collect()
}

fn render_overflow(names: BTreeSet<&str>) -> String {
    const HINT: &str = "\nsearch(query, limit?) finds matching script tool schemas.\n";
    let mut output = String::from("MCP index:");
    let mut omitted = 0;
    for name in names {
        let quoted = Value::String(name.into()).to_string();
        if output.len() + quoted.len() + HINT.len() + 40 > MCP_BUDGET_BYTES {
            omitted += 1;
            continue;
        }
        output.push(' ');
        output.push_str(&quoted);
    }
    if omitted != 0 {
        write!(output, " (+{omitted} more)").expect("writing to a String is infallible");
    }
    output.push_str(HINT);
    output
}

#[derive(Clone, Default)]
struct Generator {
    types: BTreeMap<String, String>,
}

impl Generator {
    fn render_tools(&mut self, mut tools: Vec<&ToolDeclaration>) -> String {
        tools.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        let mut output = String::new();
        for tool in tools {
            let args = self.render_root(&tool.input_schema);
            output.push_str("tools");
            for part in tool.name.split('.') {
                write!(output, "[{}]", Value::String(part.into()))
                    .expect("writing to a String is infallible");
            }
            let result = self.render_root(&tool.output_schema);
            writeln!(
                output,
                "(args:{args},options?:{{signal?:AbortSignal}}):Promise<{result}>;"
            )
            .expect("writing to a String is infallible");
        }
        output
    }

    fn render_root(&mut self, schema: &Value) -> String {
        let defs = schema.get("$defs").and_then(Value::as_object);
        let aliases: BTreeMap<_, _> = defs
            .into_iter()
            .flatten()
            .map(|(name, schema)| {
                let input = if contains_ref(schema) {
                    serde_json::json!([name, defs])
                } else {
                    schema.clone()
                };
                let hash = blake3::hash(input.to_string().as_bytes()).to_hex();
                (name.as_str(), format!("T{}", &hash[..24]))
            })
            .collect();
        for (name, definition) in defs.into_iter().flatten() {
            let alias = &aliases[name.as_str()];
            self.types
                .entry(alias.clone())
                .or_insert_with(|| render_type(definition, &aliases));
        }
        render_type(schema, &aliases)
    }

    fn render_new_aliases(&self, previous: &Self) -> String {
        let mut output = String::new();
        for (name, definition) in &self.types {
            if !previous.types.contains_key(name) {
                writeln!(output, "type {name}={definition};")
                    .expect("writing to a String is infallible");
            }
        }
        output
    }
}

fn contains_ref(schema: &Value) -> bool {
    match schema {
        Value::Object(fields) => fields.contains_key("$ref") || fields.values().any(contains_ref),
        Value::Array(items) => items.iter().any(contains_ref),
        _ => false,
    }
}

fn render_type(schema: &Value, aliases: &BTreeMap<&str, String>) -> String {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
        && let Some(pointer) = reference.strip_prefix("#/$defs/")
    {
        let name = pointer.replace("~1", "/").replace("~0", "~");
        return aliases
            .get(name.as_str())
            .cloned()
            .unwrap_or_else(|| "unknown".into());
    }
    if let Some(value) = schema.get("const") {
        return literal_type(value);
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return join_types(values.iter().map(literal_type), "|");
    }
    for (key, separator) in [("oneOf", "|"), ("anyOf", "|"), ("allOf", "&")] {
        if let Some(items) = schema.get(key).and_then(Value::as_array) {
            return join_types(
                items.iter().map(|item| render_type(item, aliases)),
                separator,
            );
        }
    }
    match schema.get("type") {
        Some(Value::Array(types)) => join_types(
            types
                .iter()
                .map(|kind| render_kind(kind.as_str(), schema, aliases)),
            "|",
        ),
        Some(kind) => render_kind(kind.as_str(), schema, aliases),
        None if schema.get("properties").is_some() => render_object(schema, aliases),
        None if schema == &Value::Bool(false) => "never".into(),
        None => "unknown".into(),
    }
}

fn literal_type(value: &Value) -> String {
    match value {
        Value::Array(_) | Value::Object(_) => "unknown".into(),
        value => value.to_string(),
    }
}

fn join_types(values: impl Iterator<Item = String>, separator: &str) -> String {
    let values = values.collect::<Vec<_>>();
    match values.as_slice() {
        [] => "never".into(),
        [one] => one.clone(),
        _ => format!("({})", values.join(separator)),
    }
}

fn render_kind(kind: Option<&str>, schema: &Value, aliases: &BTreeMap<&str, String>) -> String {
    match kind {
        Some("object") => render_object(schema, aliases),
        Some("array") => format!("Array<{}>", render_type(&schema["items"], aliases)),
        Some("integer" | "number") => "number".into(),
        Some("string")
            if schema.get("format").and_then(Value::as_str) == Some(SECRET_REF_FORMAT) =>
        {
            "`secret:${string}`".into()
        }
        Some("string") => "string".into(),
        Some("boolean") => "boolean".into(),
        Some("null") => "null".into(),
        _ => "unknown".into(),
    }
}

fn render_object(schema: &Value, aliases: &BTreeMap<&str, String>) -> String {
    let mut fields = String::from("{");
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            let required = schema["required"]
                .as_array()
                .is_some_and(|list| list.iter().any(|key| key == name));
            let optional = if required { "" } else { "?" };
            let name = Value::String(name.clone());
            let value = render_type(property, aliases);
            write!(fields, "{name}{optional}:{value};").expect("writing to a String is infallible");
        }
    }
    if fields == "{" && schema["additionalProperties"] != false {
        let value = render_type(&schema["additionalProperties"], aliases);
        write!(fields, "[key:string]:{value}").expect("writing to a String is infallible");
    }
    fields.push('}');
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mcp(name: String, input_schema: Value) -> ToolDeclaration {
        ToolDeclaration {
            name,
            description: "Query the service".into(),
            input_schema,
            output_schema: json!({}),
            exposure: ToolExposure::Platform,
            invocation: ToolInvocation::Script,
            source: ToolSource::Mcp,
        }
    }

    #[test]
    fn common_defs_share_a_single_alias() {
        let schema = json!({"$defs":{"ID":{"type":"string"}},"$ref":"#/$defs/ID"});
        let text = script_tools(&[mcp("a".into(), schema.clone()), mcp("b".into(), schema)]);
        assert_eq!(text.matches("type T").count(), 1);
        assert_eq!(text.matches("(args:T").count(), 2);
    }

    #[test]
    fn script_catalogue_describes_the_callable_nested_path_of_a_search_result() {
        let mut tool = mcp("fixture.lookup-name".into(), json!({"type":"object"}));
        tool.output_schema = json!({"type":"string"});
        let text = script_tools(std::slice::from_ref(&tool));
        assert!(text.contains(r#"tools["fixture"]["lookup-name"]("#));
        assert!(text.contains("):Promise<string>;"));
        assert!(text.contains("name.split('.').reduce"));
        assert_eq!(
            search(&[tool], "lookup-name", Some(1))[0].name,
            "fixture.lookup-name"
        );
    }

    #[test]
    fn overflowing_catalog_has_a_bounded_index_and_search() {
        let tools = (0..4000)
            .map(|index| mcp(format!("service_{index}"), json!({"type":"object"})))
            .collect::<Vec<_>>();
        let pattern = script_tools(&tools);
        assert!(
            pattern.len()
                <= MCP_BUDGET_BYTES + "<script_tools>\n</script_tools>".len() + SCRIPT_ACCESS.len()
        );
        assert!(pattern.contains("search(query, limit?)"));
        assert_eq!(search(&tools, "service_23", Some(1))[0].name, "service_23");
    }
}
