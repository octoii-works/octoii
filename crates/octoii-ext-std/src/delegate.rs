use octoii_core::driver::HarnessInstanceRef;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tool_schema::{array, object, tagged, text, variants};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HandoffProfile {
    OctoiiNative,
    External { instance: HarnessInstanceRef },
}

pub(crate) fn handoff_profile_schema() -> Value {
    variants(vec![
        tagged("kind", "octoii_native", json!({}), &[]),
        tagged(
            "kind",
            "external",
            json!({
                "instance": object(json!({
                    "driver": { "enum": ["acp", "codex", "claude"] },
                    "host": { "type": "string", "pattern": "^[0-9a-fA-F]{64}$" },
                    "instance_id": text(),
                }), &["driver", "host", "instance_id"]),
            }),
            &["instance"],
        ),
    ])
}

pub(crate) fn handoff_schema() -> Value {
    let scope_id = json!({ "type": "string", "pattern": "^[0-9a-fA-F]{32}$" });
    let line = json!({ "type": "integer", "minimum": 1 });
    let view_anchor = variants(vec![
        tagged("type", "whole", json!({}), &[]),
        tagged("type", "item", json!({ "id": text() }), &["id"]),
        tagged(
            "type",
            "lines",
            json!({ "start": line, "end": line }),
            &["start", "end"],
        ),
        tagged(
            "type",
            "element",
            json!({ "selector": text() }),
            &["selector"],
        ),
    ]);
    let anchors = variants(vec![
        tagged(
            "kind",
            "view_ref",
            json!({ "source": scope_id, "view_id": text(), "anchor": view_anchor }),
            &["source", "view_id", "anchor"],
        ),
        tagged(
            "kind",
            "artifact_id",
            json!({ "source": scope_id, "artifact_id": text() }),
            &["source", "artifact_id"],
        ),
        tagged(
            "kind",
            "scratchpad_key",
            json!({ "source": scope_id, "key": text() }),
            &["source", "key"],
        ),
        tagged(
            "kind",
            "git_ref",
            json!({ "workspace_id": text(), "revision": text() }),
            &["workspace_id", "revision"],
        ),
    ]);
    object(
        json!({
            "narrative": text(),
            "source_thread": object(json!({ "scope_id": scope_id, "seq": line }), &["scope_id", "seq"]),
            "anchors": array(anchors),
            "output_schema": {}
        }),
        &["narrative"],
    )
}
