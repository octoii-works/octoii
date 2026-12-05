use std::{collections::BTreeMap, fmt, str::FromStr};

use octoii_e2ee::ChunkCap;
use serde::{Deserialize, Serialize};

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
    Scene {
        packet: String,
    },
    Html {
        document: String,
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
            Self::Scene { .. } => ViewKind::Surface,
            Self::Html { .. } => ViewKind::Browser,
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
    #[serde(default)]
    pub revision: u64,
    pub files: BTreeMap<String, ArtifactEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactEntry {
    pub media_type: String,
    pub size: u64,
    #[serde(with = "blob_cap")]
    pub blob: ChunkCap,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSummary {
    pub title: String,
    pub file_count: usize,
    #[serde(default)]
    pub revision: u64,
}

impl From<&ArtifactManifest> for ArtifactSummary {
    fn from(manifest: &ArtifactManifest) -> Self {
        Self {
            title: manifest.title.clone(),
            file_count: manifest.files.len(),
            revision: manifest.revision,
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
        blob: ChunkCap,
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
    use octoii_e2ee::ChunkCap;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(cap: &ChunkCap, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(cap.encode()))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ChunkCap, D::Error> {
        let value = String::deserialize(deserializer)?;
        let mut bytes = [0; 64];
        hex::decode_to_slice(&value, &mut bytes).map_err(serde::de::Error::custom)?;
        ChunkCap::decode(&bytes).map_err(serde::de::Error::custom)
    }
}

pub const VIEW_SCHEME: &str = "octoii-view://";
pub const ARTIFACT_SCHEME: &str = "octoii-artifact://";
pub const THREAD_SCHEME: &str = "octoii-thread://";
pub const FILE_SCHEME: &str = "octoii-file://";

/// A reference to a durable view, artifact, or thread. IDs use one or more ASCII letters,
/// digits, hyphens, or underscores. Use the parsers to validate external input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CardRef {
    InlineView(ViewId),
    BlockView(ViewId),
    InlineArtifact(ArtifactId),
    BlockArtifact(ArtifactId),
    Thread(ThreadId),
}

#[derive(Clone, Copy, Debug, thiserror::Error, Eq, PartialEq)]
#[error("invalid Octoii card reference")]
pub struct InvalidCard;

impl CardRef {
    pub fn from_url(url: &str) -> Option<Self> {
        if let Some(id) = url.strip_prefix(VIEW_SCHEME).filter(|id| is_card_id(id)) {
            return Some(Self::InlineView(id.into()));
        }
        if let Some(id) = url
            .strip_prefix(ARTIFACT_SCHEME)
            .filter(|id| is_card_id(id))
        {
            return Some(Self::InlineArtifact(id.into()));
        }
        let id = url
            .strip_prefix(THREAD_SCHEME)
            .filter(|id| is_card_id(id))?;
        Some(Self::Thread(id.into()))
    }

    pub fn from_directive(
        name: &str,
        attrs: &[(impl AsRef<str>, impl AsRef<str>)],
    ) -> Option<Self> {
        if !matches!(name, "view" | "artifact") {
            return None;
        }
        let mut ids = attrs
            .iter()
            .filter(|(key, _)| key.as_ref() == "id")
            .map(|(_, value)| value.as_ref());
        let id = ids.next()?;
        if !is_card_id(id) || ids.next().is_some() {
            return None;
        }
        Some(match name {
            "artifact" => Self::BlockArtifact(id.into()),
            _ => Self::BlockView(id.into()),
        })
    }

    fn url_parts(&self) -> (&'static str, &str) {
        match self {
            Self::InlineView(id) | Self::BlockView(id) => (VIEW_SCHEME, id),
            Self::InlineArtifact(id) | Self::BlockArtifact(id) => (ARTIFACT_SCHEME, id),
            Self::Thread(id) => (THREAD_SCHEME, id),
        }
    }

    /// The link destination for this card. A block view links to the same view as an inline view.
    pub fn url(&self) -> String {
        let (scheme, id) = self.url_parts();
        format!("{scheme}{id}")
    }

    /// Formats a Markdown link with a literal, single-line label and a valid card ID.
    pub fn markdown_link(&self, label: &str) -> String {
        let (scheme, id) = self.url_parts();
        let mut link = String::with_capacity(label.len() + scheme.len() + id.len() + 4);
        link.push('[');
        for character in label.chars() {
            if matches!(
                character,
                '\\' | '[' | ']' | '`' | '*' | '_' | '~' | '&' | '<' | '>' | '$' | '|'
            ) {
                link.push('\\');
            }
            link.push(if character.is_control() {
                ' '
            } else {
                character
            });
        }
        link.push_str("](");
        link.push_str(scheme);
        link.push_str(id);
        link.push(')');
        link
    }
}

fn is_card_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

const BLOCK_VIEW_OPEN: &str = ":::view{id=";
const BLOCK_ARTIFACT_OPEN: &str = ":::artifact{id=";
const BLOCK_DIRECTIVE_CLOSE: &str = "}\n:::";

impl FromStr for CardRef {
    type Err = InvalidCard;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Some(card) = Self::from_url(text) {
            return Ok(card);
        }
        if let Some(id) = text
            .strip_prefix(BLOCK_VIEW_OPEN)
            .and_then(|body| body.strip_suffix(BLOCK_DIRECTIVE_CLOSE))
        {
            return Self::from_directive("view", &[("id", id)]).ok_or(InvalidCard);
        }
        let id = text
            .strip_prefix(BLOCK_ARTIFACT_OPEN)
            .and_then(|body| body.strip_suffix(BLOCK_DIRECTIVE_CLOSE))
            .ok_or(InvalidCard)?;
        Self::from_directive("artifact", &[("id", id)]).ok_or(InvalidCard)
    }
}

impl fmt::Display for CardRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlockView(id) => {
                write!(formatter, "{BLOCK_VIEW_OPEN}{id}{BLOCK_DIRECTIVE_CLOSE}")
            }
            Self::BlockArtifact(id) => {
                write!(
                    formatter,
                    "{BLOCK_ARTIFACT_OPEN}{id}{BLOCK_DIRECTIVE_CLOSE}"
                )
            }
            _ => {
                let (scheme, id) = self.url_parts();
                write!(formatter, "{scheme}{id}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cards_round_trip_through_the_three_grammar_forms() {
        for (card, source) in [
            (CardRef::InlineView("A1".into()), "octoii-view://A1"),
            (CardRef::BlockView("b-2".into()), ":::view{id=b-2}\n:::"),
            (CardRef::Thread("c_3".into()), "octoii-thread://c_3"),
        ] {
            assert_eq!(card.to_string(), source);
            assert_eq!(source.parse::<CardRef>(), Ok(card));
        }
        assert_eq!(CardRef::BlockView("b-2".into()).url(), "octoii-view://b-2");
    }

    #[test]
    fn card_urls_and_directives_validate_ids() {
        for id in ["", "a b", "a\n", "a/b", "a?x", "a#x", "a%20", "é", "a:b"] {
            assert_eq!(CardRef::from_url(&format!("{VIEW_SCHEME}{id}")), None);
            assert_eq!(CardRef::from_url(&format!("{THREAD_SCHEME}{id}")), None);
            assert_eq!(CardRef::from_directive("view", &[("id", id)]), None);
        }
        assert_eq!(
            CardRef::from_directive("view", &[("id", "a-2_B"), ("title", "Title")]),
            Some(CardRef::BlockView("a-2_B".into()))
        );
        assert_eq!(CardRef::from_directive("thread", &[("id", "a")]), None);
        assert_eq!(CardRef::from_directive("view", &[("title", "a")]), None);
        assert_eq!(
            CardRef::from_directive("view", &[("id", "a"), ("id", "b")]),
            None
        );
    }

    #[test]
    fn card_parser_rejects_noncanonical_forms() {
        for card in [
            ":view{id=a}",
            "::view{id=a}",
            ":thread{id=a}",
            ":::view{id=a}",
            ":::view{id=a}\nbody\n:::",
            ":::view{id=a}\n:::\n",
            " octoii-view://a",
            "OCTOII-view://a",
            "octoii-file://a",
            "[a](octoii-view://a)",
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
