//! Shared grammar for Octoii's native Markdown directives.

use std::{collections::BTreeSet, sync::Arc};

use octara::{WriteCx, declarative::ScenePacket};
use octara_markdown::{DirectiveAttrs, DocumentStore, ParseOptions, SlotContent, SlotId};
use octoii_client::scene::check_static_packet;

use crate::model::PeekTarget;

/// Maximum number of native directive slots rendered per Markdown document.
pub const MAX_DIRECTIVES: usize = 8;
/// Maximum bytes of directive name, attribute keys and values, and body.
pub const MAX_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Directive {
    Metrics(Vec<Metric>),
    Chart(Chart),
    Diff(Diff),
    Choice(Choice),
    Ref(Reference),
    Scene(Scene),
    Code { name: String, body: String },
    Pending(&'static str),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Metric {
    pub label: String,
    pub value: String,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetricStatus {
    Success,
    Warning,
    Error,
}

impl Metric {
    pub fn status(&self) -> Option<MetricStatus> {
        [
            ("success", MetricStatus::Success),
            ("warning", MetricStatus::Warning),
            ("error", MetricStatus::Error),
        ]
        .into_iter()
        .find_map(|(label, status)| self.detail.eq_ignore_ascii_case(label).then_some(status))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chart {
    pub kind: ChartKind,
    pub title: Option<String>,
    pub points: Vec<ChartPoint>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChartKind {
    Bar,
    Line,
    Spark,
}

impl ChartKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bar => "Bar chart",
            Self::Line => "Line chart",
            Self::Spark => "Sparkline",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChartPoint {
    pub label: String,
    /// The original number spelling as authored in the document.
    pub number: String,
    pub value: f64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diff {
    pub path: String,
    pub patch: String,
    pub complete: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Choice {
    pub id: String,
    pub mode: ChoiceMode,
    pub title: Option<String>,
    pub options: Vec<ChoiceOption>,
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChoiceMode {
    Single,
    Multi,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChoiceOption {
    pub id: String,
    pub label: String,
}

impl Choice {
    pub fn accepts(&self, ids: &[String]) -> bool {
        self.complete
            && !ids.is_empty()
            && (self.mode == ChoiceMode::Multi || ids.len() == 1)
            && ids.iter().collect::<BTreeSet<_>>().len() == ids.len()
            && ids
                .iter()
                .all(|id| self.options.iter().any(|row| row.id == *id))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reference {
    pub target: PeekTarget,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub title: Option<String>,
    packet: String,
    pub(crate) decoded: ScenePacket,
}

impl Scene {
    pub fn packet(&self) -> &str {
        &self.packet
    }
}

#[derive(Default, PartialEq)]
struct SlotAccess {
    allowed: Vec<SlotId>,
    repeated_choices: BTreeSet<Arc<str>>,
}

/// Maintains document-order limits and choice ID uniqueness using native Markdown slots.
///
/// Reuse an index for each message so Octara can retain the sealed prefix during streaming.
#[derive(Default)]
pub struct DirectiveIndex {
    document: Option<DocumentStore>,
    access: SlotAccess,
}

impl DirectiveIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates the native slots and returns whether their authorization changed.
    pub fn update(&mut self, markdown: &str, finished: bool) -> bool {
        let access = if markdown.contains(":::") {
            let document = self
                .document
                .get_or_insert_with(|| DocumentStore::new(true, ParseOptions::default()));
            document.update(markdown);
            document.set_finished(finished);
            let mut access = SlotAccess::default();
            let mut seen = BTreeSet::new();
            for slot in document.snapshot().collected.slots.iter() {
                let SlotContent::Directive { name, attrs, .. } = &slot.content else {
                    continue;
                };
                if access.allowed.len() < MAX_DIRECTIVES {
                    access.allowed.push(slot.id.clone());
                }
                if let Some(id) = choice_id(name, attrs)
                    && !seen.insert(id)
                {
                    access.repeated_choices.insert(Arc::from(id));
                }
            }
            access
        } else {
            self.document = None;
            SlotAccess::default()
        };
        if self.access == access {
            return false;
        }
        self.access = access;
        true
    }

    pub fn allows(&self, slot: &SlotId, choice_id: Option<&str>) -> bool {
        self.access.allowed.contains(slot)
            && choice_id.is_none_or(|id| !self.access.repeated_choices.contains(id))
    }

    /// Parses one native slot after applying this document's limits.
    pub fn parse_slot(
        &self,
        slot: &SlotId,
        name: &str,
        attrs: &DirectiveAttrs,
        body: &str,
        complete: bool,
    ) -> Directive {
        parse(
            name,
            attrs,
            body,
            complete,
            self.allows(slot, choice_id(name, attrs)),
        )
    }
}

/// Finds explicitly sealed, valid choices in a committed Markdown message.
pub fn committed_choices(markdown: &str) -> Vec<Choice> {
    committed(markdown, "choice", |directive| match directive {
        Directive::Choice(choice) if choice.complete => Some(choice),
        _ => None,
    })
}

/// Finds the valid native references in a committed Markdown message.
pub fn committed_references(markdown: &str) -> Vec<Reference> {
    committed(markdown, "ref", |directive| match directive {
        Directive::Ref(reference) => Some(reference),
        _ => None,
    })
}

fn committed<T>(
    markdown: &str,
    directive_name: &str,
    mut extract: impl FnMut(Directive) -> Option<T>,
) -> Vec<T> {
    let mut index = DirectiveIndex::new();
    index.update(markdown, true);
    let Some(document) = &index.document else {
        return Vec::new();
    };
    document
        .snapshot()
        .collected
        .slots
        .iter()
        .filter_map(|slot| {
            let SlotContent::Directive {
                name,
                attrs,
                body,
                is_complete,
            } = &slot.content
            else {
                return None;
            };
            if name.as_ref() != directive_name {
                return None;
            }
            extract(index.parse_slot(&slot.id, name, attrs, body, *is_complete))
        })
        .collect()
}

/// Formats an ordinary user reply. The caller owns validation and send authorization.
pub fn choice_reply(id: &str, options: &[String], note: &str) -> String {
    let options = options
        .iter()
        .map(|option| format!("[{option}]"))
        .collect::<Vec<_>>();
    let mut reply = format!("Choice {id}: {}", options.join(", "));
    if !note.is_empty() {
        reply.push_str("\n\n");
        reply.push_str(note);
    }
    reply
}

/// Parses one native directive body. An invalid or unauthorized directive is literal code.
pub fn parse(
    name: &str,
    attrs: &DirectiveAttrs,
    body: &str,
    complete: bool,
    allowed: bool,
) -> Directive {
    if !allowed || !valid_size(name, attrs, body) {
        return code(name, body);
    }
    let lines = if !complete && matches!(name, "metrics" | "chart" | "diff" | "choice") {
        complete_lines(body)
    } else {
        body
    };
    parse_body(name, attrs, lines, complete).unwrap_or_else(|| code(name, lines))
}

fn parse_body(name: &str, attrs: &DirectiveAttrs, body: &str, complete: bool) -> Option<Directive> {
    let empty = body.trim().is_empty();
    let title = || attribute(attrs, "title").map(str::trim).map(str::to_owned);
    match name {
        "metrics" if attrs.is_empty() => {
            if empty {
                return (!complete).then_some(Directive::Pending("Waiting for metrics…"));
            }
            Some(Directive::Metrics(
                fields(body)
                    .map(|row| {
                        let [label, value, detail] = row?;
                        Some(Metric {
                            label: label.into(),
                            value: value.into(),
                            detail: detail.into(),
                        })
                    })
                    .collect::<Option<_>>()?,
            ))
        }
        "chart" if has_attrs(attrs, &["kind", "title"]) => {
            let kind = match attribute(attrs, "kind")? {
                "bar" => ChartKind::Bar,
                "line" => ChartKind::Line,
                "spark" => ChartKind::Spark,
                _ => return None,
            };
            if empty {
                return (!complete).then_some(Directive::Pending("Waiting for chart data…"));
            }
            let points = fields(body)
                .map(|row| {
                    let [label, number] = row?;
                    let value = number
                        .parse::<f64>()
                        .ok()
                        .filter(|value| value.is_finite())?;
                    Some(ChartPoint {
                        label: label.into(),
                        number: number.into(),
                        value,
                    })
                })
                .collect::<Option<_>>()?;
            Some(Directive::Chart(Chart {
                kind,
                title: title(),
                points,
            }))
        }
        "diff" if has_attrs(attrs, &["path"]) => {
            let path = attribute(attrs, "path")?;
            if body.is_empty() {
                return (!complete).then_some(Directive::Pending("Waiting for diff…"));
            }
            valid_diff(body, complete).then(|| {
                Directive::Diff(Diff {
                    path: path.into(),
                    patch: body.into(),
                    complete,
                })
            })
        }
        "choice" if has_attrs(attrs, &["id", "mode", "title"]) => {
            let id = attribute(attrs, "id").filter(|id| valid_id(id))?;
            let mode = match attribute(attrs, "mode")? {
                "single" => ChoiceMode::Single,
                "multi" => ChoiceMode::Multi,
                _ => return None,
            };
            if empty {
                return (!complete).then_some(Directive::Pending("Waiting for options…"));
            }
            Some(Directive::Choice(Choice {
                id: id.into(),
                mode,
                title: title(),
                options: choice_options(body)?,
                complete,
            }))
        }
        "ref" if empty && has_attrs(attrs, &["proc", "block"]) => {
            let (target, label) = match (attribute(attrs, "proc"), attribute(attrs, "block")) {
                (Some(proc), None) => (PeekTarget::Proc(proc.parse().ok()?), proc),
                (None, Some(block)) => (PeekTarget::Block(block.parse().ok()?), block),
                _ => return None,
            };
            Some(Directive::Ref(Reference {
                target,
                label: label.into(),
            }))
        }
        "scene" if has_attrs(attrs, &["title"]) => {
            if !complete {
                return Some(Directive::Pending("Waiting for scene…"));
            }
            check_static_packet(body).ok()?;
            let decoded = ScenePacket::parse(body).ok()?;
            // Lower once to check palette references and layout even on hosts
            // which only display the textual summary.
            drop(
                decoded
                    .clone()
                    .into_view::<fn(&mut WriteCx<'_>)>(|_| None)
                    .ok()?,
            );
            Some(Directive::Scene(Scene {
                title: attribute(attrs, "title").map(str::to_owned),
                packet: body.into(),
                decoded,
            }))
        }
        _ => None,
    }
}

fn choice_options(lines: &str) -> Option<Vec<ChoiceOption>> {
    let mut seen = BTreeSet::new();
    lines
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (id, label) = line.strip_prefix("- [")?.split_once("] ")?;
            let label = label.trim();
            if id.is_empty()
                || id.contains(['[', ']'])
                || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
                || label.is_empty()
                || !seen.insert(id)
            {
                return None;
            }
            Some(ChoiceOption {
                id: id.into(),
                label: label.into(),
            })
        })
        .collect()
}

fn fields<const N: usize>(lines: &str) -> impl Iterator<Item = Option<[&str; N]>> {
    lines
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut fields = line.split('|').map(str::trim);
            let mut row = [""; N];
            for field in &mut row {
                *field = fields.next().filter(|value| !value.is_empty())?;
            }
            fields.next().is_none().then_some(row)
        })
}

fn attribute<'a>(attrs: &'a DirectiveAttrs, name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find_map(|(key, value)| (key.as_ref() == name).then_some(value.as_ref()))
}

fn choice_id<'a>(name: &str, attrs: &'a DirectiveAttrs) -> Option<&'a str> {
    (name == "choice").then(|| attribute(attrs, "id")).flatten()
}

fn has_attrs(attrs: &DirectiveAttrs, names: &[&str]) -> bool {
    let mut seen = BTreeSet::new();
    attrs.iter().all(|(key, value)| {
        names.contains(&key.as_ref())
            && seen.insert(key.as_ref())
            && !value.trim().is_empty()
            && !value.chars().any(char::is_control)
    })
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_size(name: &str, attrs: &DirectiveAttrs, body: &str) -> bool {
    attrs.iter().fold(
        name.len().saturating_add(body.len()),
        |bytes, (key, value)| bytes.saturating_add(key.len()).saturating_add(value.len()),
    ) <= MAX_BYTES
}

fn complete_lines(body: &str) -> &str {
    body.rfind(['\n', '\r']).map_or("", |end| &body[..=end])
}

fn code(name: &str, body: &str) -> Directive {
    Directive::Code {
        name: name[..name.floor_char_boundary(160)].into(),
        body: body[..body.floor_char_boundary(MAX_BYTES)].into(),
    }
}

fn valid_diff(patch: &str, complete: bool) -> bool {
    let mut remaining = None;
    for line in patch.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            if remaining.is_some_and(|counts| counts != (0, 0)) {
                return false;
            }
            let Some((ranges, _section)) = header.split_once(" @@") else {
                return false;
            };
            let Some((old, new)) = ranges.split_once(' ') else {
                return false;
            };
            remaining = diff_count(old, '-').zip(diff_count(new, '+'));
            if remaining.is_none() {
                return false;
            }
        } else if line == "\\ No newline at end of file" && remaining.is_some() {
            continue;
        } else if let Some((old, new)) = &mut remaining
            && (*old != 0 || *new != 0)
        {
            let (from_old, from_new) = match line.as_bytes().first() {
                Some(b' ') => (1, 1),
                Some(b'-') => (1, 0),
                Some(b'+') => (0, 1),
                _ => return false,
            };
            if *old < from_old || *new < from_new {
                return false;
            }
            *old -= from_old;
            *new -= from_new;
        } else if ![
            "diff --git ",
            "index ",
            "new file mode ",
            "deleted file mode ",
            "old mode ",
            "new mode ",
            "similarity index ",
            "rename from ",
            "rename to ",
            "--- ",
            "+++ ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        {
            return false;
        }
    }
    !complete || remaining == Some((0, 0))
}

fn diff_count(range: &str, sign: char) -> Option<u64> {
    let range = range.strip_prefix(sign)?;
    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
    start.parse::<u64>().ok()?;
    count.parse().ok()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(pairs: &[(&str, &str)]) -> DirectiveAttrs {
        pairs
            .iter()
            .map(|&(key, value)| (Arc::from(key), Arc::from(value)))
            .collect()
    }

    #[test]
    fn metrics_and_charts_share_strict_fields_and_stream_only_complete_rows() {
        let no_attrs = attrs(&[]);
        assert!(matches!(
            parse("metrics", &no_attrs, "Partial", false, true),
            Directive::Pending(_)
        ));
        let Directive::Metrics(metrics) = parse(
            "metrics",
            &no_attrs,
            " Uptime | 99.9% | WARNING \r\nPartial",
            false,
            true,
        ) else {
            panic!("expected streamed metrics")
        };
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Uptime");
        assert_eq!(metrics[0].status(), Some(MetricStatus::Warning));
        for body in [" \n", "A | B", "A | | C", "A | B | C | D", "a|b|c\ninvalid"] {
            assert!(matches!(
                parse("metrics", &no_attrs, body, true, true),
                Directive::Code { .. }
            ));
        }

        for (label, kind) in [
            ("bar", ChartKind::Bar),
            ("line", ChartKind::Line),
            ("spark", ChartKind::Spark),
        ] {
            let options = attrs(&[("kind", label), ("title", " Balance ")]);
            let Directive::Chart(chart) =
                parse("chart", &options, "α | -1.25\nβ | 2e6", true, true)
            else {
                panic!("expected a parsed chart")
            };
            assert_eq!(chart.kind, kind);
            assert_eq!(chart.title.as_deref(), Some("Balance"));
            assert_eq!(chart.points[1].number, "2e6");
            assert_eq!(chart.points[1].value, 2_000_000.0);
        }
        for body in [
            "A | NaN",
            "A | -inf",
            "A | 1e999",
            " | 2",
            "A | 2 | 3",
            "A | 2\nB | x",
        ] {
            assert!(matches!(
                parse("chart", &attrs(&[("kind", "line")]), body, true, true),
                Directive::Code { .. }
            ));
        }
        assert!(matches!(
            parse("chart", &attrs(&[("kind", "pie")]), "A | 2", true, true),
            Directive::Code { .. }
        ));
    }

    #[test]
    fn choices_validate_exact_ids_cardinality_and_option_syntax() {
        let body = "- [first] First option\n- [第二] Second option";
        let single_attrs = attrs(&[("id", "c1"), ("mode", "single"), ("title", " Review ")]);
        let multi_attrs = attrs(&[("id", "c2"), ("mode", "multi")]);
        let Directive::Choice(single) = parse("choice", &single_attrs, body, true, true) else {
            panic!("expected a single choice")
        };
        let Directive::Choice(multi) = parse("choice", &multi_attrs, body, true, true) else {
            panic!("expected a multiple choice")
        };
        assert_eq!(single.title.as_deref(), Some("Review"));
        assert!(single.accepts(&["第二".into()]));
        assert!(multi.accepts(&["第二".into(), "first".into()]));
        assert!(!single.accepts(&["first".into(), "第二".into()]));
        assert!(!multi.accepts(&[]));
        assert!(!multi.accepts(&["FIRST".into()]));
        assert!(!multi.accepts(&["first".into(), "first".into()]));
        let Directive::Choice(streamed) = parse("choice", &multi_attrs, body, false, true) else {
            panic!("expected one completed streamed option")
        };
        assert_eq!(streamed.options.len(), 1);
        assert!(!streamed.accepts(&["first".into()]));
        for invalid in [
            "",
            "- [] Label",
            "- [bad key] Label",
            "- [missing] ",
            "- [same] One\n- [same] Two",
            "unexpected\n- [valid] Label",
        ] {
            assert!(matches!(
                parse("choice", &single_attrs, invalid, true, true),
                Directive::Code { .. }
            ));
        }
        assert!(matches!(
            parse(
                "choice",
                &attrs(&[("mode", "multiple"), ("id", "bad")]),
                body,
                true,
                true
            ),
            Directive::Code { .. }
        ));
        assert_eq!(
            choice_reply(&single.id, &["第二".into()], " note "),
            "Choice c1: [第二]\n\n note "
        );
    }

    #[test]
    fn committed_choices_use_native_order_fences_and_document_wide_uniqueness() {
        let visible = "> :::choice id=quoted mode=single\n> - [a] A\n> :::\n\n";
        let duplicate = ":::choice id=dup mode=single\n- [a] A\n:::\n\n";
        let unclosed = ":::choice id=unclosed mode=single\n- [a] A";
        let code = "~~~markdown\n:::choice id=quoted mode=multi\n- [b] B\n:::\n~~~\n\n";
        let extras = ":::metrics\nA | 1 | success\n:::\n\n".repeat(MAX_DIRECTIVES - 2);
        let markdown = format!("{code}{visible}{duplicate}{extras}{duplicate}{unclosed}");
        let choices = committed_choices(&markdown);
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["quoted"]
        );
        assert!(committed_choices(unclosed).is_empty());
        assert!(committed_choices(&format!("{extras}{extras}{visible}")).is_empty());
    }

    #[test]
    fn committed_references_use_native_slots_and_document_limits() {
        let code = "~~~markdown\n:::ref proc=ignored\n:::\n~~~\n\n";
        let nested = "> :::ref proc=p2\n> :::\n\n";
        let open = ":::ref proc=p3\n";
        assert_eq!(
            committed_references(&format!("{code}{nested}{open}"))
                .into_iter()
                .map(|reference| reference.label)
                .collect::<Vec<_>>(),
            ["p2", "p3"],
        );
        let other_directives = ":::metrics\nA | 1 | success\n:::\n\n".repeat(MAX_DIRECTIVES);
        assert!(committed_references(&format!("{other_directives}{nested}")).is_empty());
    }

    #[test]
    fn index_drops_previous_slots_and_bounded_fallback_stays_literal() {
        let mut index = DirectiveIndex::new();
        assert!(index.update(":::metrics\nA | 1 | success\n:::", true));
        let slot = index.access.allowed[0].clone();
        assert!(index.allows(&slot, None));
        assert!(index.update("Ordinary text", true));
        assert!(!index.allows(&slot, None));
        let oversized = "界".repeat(MAX_BYTES / 3 + 1);
        let Directive::Code { name, body } = parse("metrics", &attrs(&[]), &oversized, true, true)
        else {
            panic!("expected a literal fallback")
        };
        assert_eq!(name, "metrics");
        assert!(body.len() <= MAX_BYTES);
        assert!(oversized.starts_with(&body));

        for name in ["approval", "secret", "auth"] {
            assert_eq!(
                parse(name, &attrs(&[]), "invented privilege", true, true),
                Directive::Code {
                    name: name.into(),
                    body: "invented privilege".into()
                },
            );
        }
    }

    #[test]
    fn diff_refs_and_scenes_are_typed_only_after_their_policy_checks() {
        let diff_attrs = attrs(&[("path", "src/example.rs")]);
        let partial = "@@ -1 +1 @@\n-old\n+dr";
        let Directive::Diff(diff) = parse("diff", &diff_attrs, partial, false, true) else {
            panic!("expected a partial unified diff")
        };
        assert_eq!(diff.patch, "@@ -1 +1 @@\n-old\n");
        assert!(!diff.complete);
        assert!(matches!(
            parse("diff", &diff_attrs, "@@ -1 +1 @@\n-old\n", true, true),
            Directive::Code { .. }
        ));
        assert!(matches!(
            parse("ref", &attrs(&[("proc", "p2")]), "", false, true),
            Directive::Ref(Reference { target: PeekTarget::Proc(_), label }) if label == "p2"
        ));
        assert!(matches!(
            parse(
                "ref",
                &attrs(&[("proc", "p2"), ("block", "b1")]),
                "",
                true,
                true
            ),
            Directive::Code { .. }
        ));

        let packet =
            r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"text","value":"Safe"}}]}"#;
        assert!(matches!(
            parse("scene", &attrs(&[]), packet, false, true),
            Directive::Pending(_)
        ));
        let Directive::Scene(scene) = parse("scene", &attrs(&[]), packet, true, true) else {
            panic!("expected a validated scene")
        };
        assert_eq!(scene.packet(), packet);
        for packet in [
            r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"press":"approve"}]}"#,
            r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"style":{"background":"missing"}}]}"#,
            r#"{"format":"unknown","nodes":[{"content":{"kind":"box"}}]}"#,
        ] {
            assert!(matches!(
                parse("scene", &attrs(&[]), packet, true, true),
                Directive::Code { .. }
            ));
        }
    }
}
