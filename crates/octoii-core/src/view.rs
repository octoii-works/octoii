use std::{collections::BTreeMap, fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use siphon_db::BlobCap;

use crate::schema::{ArtifactId, ThreadId, ViewId};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewKind {
    Surface,
    File,
    Diff,
    Artifact,
    Browser,
    Terminal,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewTarget {
    File {
        path: String,
        start_line: Option<u64>,
        end_line: Option<u64>,
    },
    Diff {
        old: Option<String>,
        new: Option<String>,
        path: Option<String>,
    },
    Artifact {
        artifact_id: ArtifactId,
        path: Option<String>,
    },
    Browser {
        page: String,
    },
    Terminal {
        terminal: String,
    },
}

impl ViewTarget {
    pub fn kind(&self) -> ViewKind {
        match self {
            Self::File { .. } => ViewKind::File,
            Self::Diff { .. } => ViewKind::Diff,
            Self::Artifact { .. } => ViewKind::Artifact,
            Self::Browser { .. } => ViewKind::Browser,
            Self::Terminal { .. } => ViewKind::Terminal,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SurfaceContent {
    Detail {
        summary: Option<String>,
        markdown: String,
        metadata: Vec<MetadataItem>,
    },
    Table {
        columns: Vec<TableColumn>,
        rows: Vec<TableRow>,
        caption: Option<String>,
    },
    Metrics {
        items: Vec<MetricItem>,
    },
    Checklist {
        items: Vec<ChecklistItem>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataItem {
    pub id: String,
    pub label: String,
    pub value: String,
    pub target: Option<ViewTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableColumn {
    pub id: String,
    pub label: String,
    pub target: Option<ViewTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableRow {
    pub id: String,
    pub cells: Vec<String>,
    pub target: Option<ViewTarget>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricItem {
    pub id: String,
    pub label: String,
    pub value: f64,
    pub unit: Option<String>,
    pub detail: Option<String>,
    pub target: Option<ViewTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecklistStatus {
    Pass,
    Fail,
    Skipped,
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChecklistItem {
    pub id: String,
    pub label: String,
    pub status: ChecklistStatus,
    pub scope: Option<String>,
    pub detail: Option<String>,
    pub target: Option<ViewTarget>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ViewPayload {
    Surface(SurfaceContent),
    Target(ViewTarget),
}

impl ViewPayload {
    pub fn kind(&self) -> ViewKind {
        match self {
            Self::Surface(_) => ViewKind::Surface,
            Self::Target(target) => target.kind(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DurableView {
    pub id: ViewId,
    pub title: String,
    pub revision: u64,
    pub open: bool,
    pub content: ViewPayload,
}

impl DurableView {
    pub fn kind(&self) -> ViewKind {
        self.content.kind()
    }
}

impl Serialize for DurableView {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Record<'a> {
            id: &'a str,
            kind: ViewKind,
            title: &'a str,
            revision: u64,
            open: bool,
            content: &'a ViewPayload,
        }

        Record {
            id: &self.id,
            kind: self.kind(),
            title: &self.title,
            revision: self.revision,
            open: self.open,
            content: &self.content,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DurableView {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Record {
            id: ViewId,
            kind: ViewKind,
            title: String,
            revision: u64,
            open: bool,
            content: ViewPayload,
        }

        let Record {
            id,
            kind,
            title,
            revision,
            open,
            content,
        } = Record::deserialize(deserializer)?;
        if kind != content.kind() {
            return Err(serde::de::Error::custom("view kind does not match content"));
        }
        Ok(Self {
            id,
            title,
            revision,
            open,
            content,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewSummary {
    pub kind: ViewKind,
    pub title: String,
    pub revision: u64,
    pub open: bool,
}

impl From<&DurableView> for ViewSummary {
    fn from(view: &DurableView) -> Self {
        Self {
            kind: view.kind(),
            title: view.title.clone(),
            revision: view.revision,
            open: view.open,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewIndex {
    pub views: BTreeMap<ViewId, ViewSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactManifest {
    pub id: ArtifactId,
    pub title: String,
    pub files: BTreeMap<String, ArtifactEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactEntry {
    pub media_type: String,
    pub size: u64,
    #[serde(with = "blob_cap")]
    pub blob: BlobCap,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSummary {
    pub title: String,
    pub file_count: usize,
}

impl From<&ArtifactManifest> for ArtifactSummary {
    fn from(manifest: &ArtifactManifest) -> Self {
        Self {
            title: manifest.title.clone(),
            file_count: manifest.files.len(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactIndex {
    pub artifacts: BTreeMap<ArtifactId, ArtifactSummary>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewAnchor {
    Whole,
    Item { id: String },
    Lines { start: u64, end: u64 },
    Element { selector: String },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewEvidence {
    Text {
        snippet: String,
    },
    Snapshot {
        #[serde(with = "blob_cap")]
        blob: BlobCap,
        media_type: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewRef {
    pub view_id: ViewId,
    pub kind: ViewKind,
    pub anchor: ViewAnchor,
    pub evidence: ViewEvidence,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveViewContext {
    pub view_id: ViewId,
    pub kind: ViewKind,
    pub location: ViewAnchor,
}

pub mod blob_cap {
    use serde::{Deserialize, Deserializer, Serializer};
    use siphon_db::BlobCap;

    pub fn serialize<S: Serializer>(cap: &BlobCap, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(cap.encode()))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BlobCap, D::Error> {
        let value = String::deserialize(deserializer)?;
        let mut bytes = [0; 64];
        hex::decode_to_slice(&value, &mut bytes).map_err(serde::de::Error::custom)?;
        BlobCap::decode(&bytes).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CardRef {
    InlineView(ViewId),
    BlockView(ViewId),
    Thread(ThreadId),
}

#[derive(Clone, Copy, Debug, thiserror::Error, Eq, PartialEq)]
#[error("invalid Octoii card reference")]
pub struct InvalidCard;

impl FromStr for CardRef {
    type Err = InvalidCard;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (name, id) = text.split_once("{id=").ok_or(InvalidCard)?;
        let id = id.strip_suffix('}').ok_or(InvalidCard)?;
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(InvalidCard);
        }
        match name {
            ":view" => Ok(Self::InlineView(id.into())),
            "::view" => Ok(Self::BlockView(id.into())),
            ":thread" => Ok(Self::Thread(id.into())),
            _ => Err(InvalidCard),
        }
    }
}

impl fmt::Display for CardRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (prefix, id) = match self {
            Self::InlineView(id) => (":view", id),
            Self::BlockView(id) => ("::view", id),
            Self::Thread(id) => (":thread", id),
        };
        write!(formatter, "{prefix}{{id={id}}}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cards_round_trip_through_the_three_grammar_forms() {
        for card in [":view{id=a}", "::view{id=b-2}", ":thread{id=c_3}"] {
            assert_eq!(card.parse::<CardRef>().unwrap().to_string(), card);
        }
        for card in [
            ":view{id=}",
            ":view{id=a}suffix",
            ":view{id=a b}",
            "::thread{id=c}",
        ] {
            assert_eq!(card.parse::<CardRef>(), Err(InvalidCard));
        }
    }

    #[test]
    fn surface_primitives_reject_arbitrary_styles_and_buttons() {
        assert!(
            serde_json::from_value::<SurfaceContent>(json!({
                "type": "detail", "markdown": "hello", "metadata": [], "css": "color: red"
            }))
            .is_err()
        );
        assert!(serde_json::from_value::<SurfaceContent>(json!({
            "type": "checklist", "items": [{"id": "x", "label": "Check", "status": "pending", "on_click": "write"}]
        })).is_err());
    }

    #[test]
    fn durable_view_round_trips_a_flat_file_target() {
        let view = DurableView {
            id: "view".into(),
            title: "File".into(),
            revision: 1,
            open: true,
            content: ViewPayload::Target(ViewTarget::File {
                path: "file.rs".into(),
                start_line: Some(1),
                end_line: None,
            }),
        };
        let mut value = serde_json::to_value(&view).unwrap();
        assert_eq!(value["kind"], "file");
        assert_eq!(value["content"]["path"], "file.rs");
        assert_eq!(
            serde_json::from_value::<DurableView>(value.clone()).unwrap(),
            view
        );
        value["kind"] = json!("terminal");
        assert!(serde_json::from_value::<DurableView>(value).is_err());
    }
}
