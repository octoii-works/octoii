use octoii_core::declarations::{Exposure, ToolDeclaration, ToolSource};
use serde_json::{Value, json};

pub fn declarations() -> Vec<ToolDeclaration> {
    use Exposure::{Both, Direct, Script};

    vec![
        tool(
            "memory",
            Both,
            "Read, search or write long-term user memory.",
            variants(vec![
                action("read", json!({"query":text()}), &[]),
                action("search", json!({"query":text()}), &["query"]),
                action(
                    "write",
                    json!({"id":text(),"title":text(),"body":text(),"scope_tag":text()}),
                    &["id", "title", "body"],
                ),
            ]),
        ),
        tool(
            "skills",
            Both,
            "Find reusable skills from memory.",
            object(json!({"query":text()}), &[]),
        ),
        tool(
            "web_search",
            Both,
            "Search the web through the configured search provider.",
            object(json!({"query":text(),"limit":integer()}), &["query"]),
        ),
        tool(
            "read",
            Both,
            "Read workspace text (1-based lines), an image, or PDF pages.",
            object(
                json!({ "path": text(), "offset": integer(), "limit": integer(), "page": integer(), "pages": integer() }),
                &["path"],
            ),
        ),
        tool(
            "write",
            Both,
            "Write UTF-8 text to a workspace file.",
            object(
                json!({ "path": text(), "content": text() }),
                &["path", "content"],
            ),
        ),
        tool(
            "edit",
            Both,
            "Replace the single exact occurrence of old text in a workspace file.",
            object(
                json!({ "path": text(), "old": text(), "new": text() }),
                &["path", "old", "new"],
            ),
        ),
        tool(
            "glob",
            Both,
            "Find workspace paths matching a glob pattern.",
            search_schema(),
        ),
        tool(
            "grep",
            Both,
            "Find lines containing a literal string in workspace files.",
            search_schema(),
        ),
        tool(
            "shell",
            Both,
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
        ),
        tool(
            "artifact",
            Both,
            "Publish, update, or read immutable artifact files stored as Siphon blobs.",
            variants(vec![
                action(
                    "create",
                    json!({ "title": text(), "files": named_strings(), "local_files": named_strings() }),
                    &["title"],
                ),
                action(
                    "update",
                    json!({ "id": text(), "title": text(), "files": named_strings(), "local_files": named_strings(), "remove": array(text()) }),
                    &["id"],
                ),
                action(
                    "read",
                    json!({ "id": text(), "path": text(), "offset": integer(), "limit": integer() }),
                    &["id"],
                ),
                action("list", json!({}), &[]),
            ]),
        ),
        tool(
            "view",
            Both,
            "Present, update, inspect, list, or close a durable view.",
            view_schema(),
        ),
        tool(
            "web_fetch",
            Both,
            "Fetch a public HTTP(S) text resource with validated redirects and a byte limit.",
            object(json!({ "url": text(), "max_bytes": integer() }), &["url"]),
        ),
        tool(
            "watch",
            Both,
            "Suspend for a durable timer, GitHub pull request check, or webhook.",
            variants(vec![
                action(
                    "timer",
                    json!({ "after_seconds": integer(), "until": text(), "reason": text() }),
                    &["reason"],
                ),
                action(
                    "github_pr",
                    json!({ "repository": text(), "pull_request": integer(), "head": text(), "check_run": text() }),
                    &["repository", "pull_request", "head"],
                ),
                action(
                    "webhook",
                    json!({ "filter": { "type": "object" } }),
                    &["filter"],
                ),
                action("cancel", json!({ "id": text() }), &["id"]),
            ]),
        ),
        tool(
            "execute",
            Direct,
            "Execute deterministic async JavaScript with tools.*, search(query, limit?), text(), image() and console.log(). Inner calls obey the thread's permissions.",
            object(json!({"code":text()}), &["code"]),
        ),
        tool(
            "question",
            Direct,
            "Ask the user for a response before continuing.",
            object(json!({ "prompt": text() }), &["prompt"]),
        ),
        tool(
            "delegate",
            Direct,
            "Start an Explorer or Working child thread with a prompt.",
            object(
                json!({ "title": text(), "prompt": text(), "audience": { "enum": ["explorer", "working"] } }),
                &["title", "prompt"],
            ),
        ),
        tool(
            "thread",
            Script,
            "Read an authorized thread or send a durable signal to it.",
            variants(vec![
                action(
                    "read",
                    json!({ "scope_id": text(), "limit": integer() }),
                    &[],
                ),
                action(
                    "send",
                    json!({ "scope_id": text(), "message": text() }),
                    &["scope_id", "message"],
                ),
            ]),
        ),
        tool(
            "terminal",
            Script,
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
        ),
    ]
}

fn tool(name: &str, exposure: Exposure, description: &str, input_schema: Value) -> ToolDeclaration {
    ToolDeclaration {
        name: name.into(),
        description: description.into(),
        exposure,
        source: ToolSource::Native,
        input_schema,
    }
}

fn text() -> Value {
    json!({ "type": "string" })
}

fn integer() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
}

fn action(name: &str, properties: Value, required: &[&str]) -> Value {
    tagged("action", name, properties, required)
}

fn tagged(tag: &str, name: &str, mut properties: Value, required: &[&str]) -> Value {
    properties[tag] = json!({ "const": name });
    let mut required = required.to_vec();
    required.push(tag);
    object(properties, &required)
}

fn variants(options: Vec<Value>) -> Value {
    // Both provider request formats require a top-level object schema.
    json!({ "type": "object", "oneOf": options })
}

fn array(items: Value) -> Value {
    json!({ "type": "array", "items": items })
}

fn named_strings() -> Value {
    json!({ "type": "object", "additionalProperties": text() })
}

fn search_schema() -> Value {
    object(
        json!({ "root": text(), "pattern": text(), "limit": integer() }),
        &["pattern"],
    )
}

fn shell_cursor() -> Value {
    json!({ "id": text(), "stdout_offset": integer(), "stderr_offset": integer() })
}

fn view_schema() -> Value {
    let content = json!({ "$ref": "#/$defs/ViewContent" });
    let target = json!({ "$ref": "#/$defs/ViewTarget" });
    let mut schema = variants(vec![
        action(
            "present",
            json!({ "title": text(), "content": content }),
            &["title", "content"],
        ),
        action(
            "update",
            json!({ "id": text(), "title": text(), "content": content }),
            &["id"],
        ),
        action("show", json!({ "id": text() }), &["id"]),
        action("list", json!({}), &[]),
        action("close", json!({ "id": text() }), &["id"]),
    ]);
    let column = object(
        json!({ "id": text(), "label": text(), "target": target }),
        &["id", "label"],
    );
    let row = object(
        json!({ "id": text(), "cells": array(text()), "target": target }),
        &["id", "cells"],
    );
    let metadata = object(
        json!({ "id": text(), "label": text(), "value": text(), "target": target }),
        &["id", "label", "value"],
    );
    let metric = object(
        json!({
            "id": text(), "label": text(), "value": { "type": "number" }, "unit": text(), "detail": text(), "target": target
        }),
        &["id", "label", "value"],
    );
    let checklist = object(
        json!({
            "id": text(), "label": text(), "status": { "enum": ["pass", "fail", "skipped", "pending"] },
            "scope": text(), "detail": text(), "target": target
        }),
        &["id", "label", "status"],
    );
    schema["$defs"] = json!({
        "ViewContent": variants(vec![
            target,
            tagged("type", "detail", json!({ "summary": text(), "markdown": text(), "metadata": array(metadata) }), &["markdown", "metadata"]),
            tagged("type", "table", json!({ "columns": array(column), "rows": array(row), "caption": text() }), &["columns", "rows"]),
            tagged("type", "metrics", json!({ "items": array(metric) }), &["items"]),
            tagged("type", "checklist", json!({ "items": array(checklist) }), &["items"]),
        ]),
        "ViewTarget": variants(vec![
            tagged("kind", "file", json!({ "path": text(), "start_line": integer(), "end_line": integer() }), &["path"]),
            tagged("kind", "diff", json!({ "old": text(), "new": text(), "path": text() }), &[]),
            tagged("kind", "artifact", json!({ "artifact_id": text(), "path": text() }), &["artifact_id"]),
            tagged("kind", "browser", json!({ "page": text() }), &["page"]),
            tagged("kind", "terminal", json!({ "terminal": text() }), &["terminal"]),
        ])
    });
    schema
}
