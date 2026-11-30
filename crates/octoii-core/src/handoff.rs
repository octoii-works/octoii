//! Durable context references shared by thread delegation and provider handoff.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use siphon_store::ScopeId;

use crate::schema::{ArtifactId, ViewId, WorkspaceId, scope_id};
use crate::view::ViewAnchor;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    pub narrative: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_thread: Option<ThreadCursor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anchors: Vec<HandoffAnchor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

impl Handoff {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.narrative.trim().is_empty() || self.narrative.len() > 24 * 1024 {
            return Err("handoff narrative must be nonempty and at most 24 KiB");
        }
        if self.anchors.len() > 64
            || serde_json::to_vec(self).is_ok_and(|wire| wire.len() > 32 * 1024)
        {
            return Err("handoff must contain at most 64 anchors and fit in 32 KiB");
        }
        if self
            .output_schema
            .as_ref()
            .is_some_and(|schema| !schema.is_object() && !schema.is_boolean())
        {
            return Err("handoff output schema must be a JSON Schema object or boolean");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadCursor {
    #[serde(with = "scope_id")]
    pub scope_id: ScopeId,
    pub seq: NonZeroU64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HandoffAnchor {
    ViewRef {
        #[serde(with = "scope_id")]
        source: ScopeId,
        view_id: ViewId,
        anchor: ViewAnchor,
    },
    ArtifactId {
        #[serde(with = "scope_id")]
        source: ScopeId,
        artifact_id: ArtifactId,
    },
    ScratchpadKey {
        #[serde(with = "scope_id")]
        source: ScopeId,
        key: String,
    },
    GitRef {
        workspace_id: WorkspaceId,
        revision: String,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json, to_value};

    use super::*;

    #[test]
    fn markdown_is_the_only_required_field() {
        let wire = json!({ "narrative": "## Decision\n\nUse the existing reducer." });
        let handoff: Handoff = from_value(wire.clone()).unwrap();
        assert_eq!(to_value(handoff).unwrap(), wire);
        assert!(from_value::<Handoff>(json!({})).is_err());
    }

    #[test]
    fn anchors_name_sources_and_reject_inline_content() {
        let source = hex::encode([42; 16]);
        let mut wire = json!({
            "narrative": "Read the artifact and report the result.",
            "source_thread": { "scope_id": source, "seq": 8 },
            "anchors": [{ "kind": "artifact_id", "source": source, "artifact_id": "run" }],
            "output_schema": { "type": "object" }
        });
        let handoff: Handoff = from_value(wire.clone()).unwrap();
        assert_eq!(to_value(handoff).unwrap(), wire);
        wire["anchors"][0]["inline_content"] = json!("artifact bytes");
        assert!(from_value::<Handoff>(wire).is_err());
    }
}
