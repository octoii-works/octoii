//! The portable, static subset of the `octara.scene/1` packet format.

use std::collections::BTreeMap;

use serde::Deserialize;

const FORMAT: &str = "octara.scene/1";
const MAX_BYTES: usize = 16 * 1024;
const MAX_NODES: usize = 256;
const MAX_DEPTH: usize = 24;
const MAX_PIXELS: f32 = 16_384.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Packet {
    format: String,
    #[serde(default)]
    palette: BTreeMap<String, [u8; 4]>,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    content: Content,
    #[serde(default)]
    children: Vec<Node>,
    #[serde(default)]
    style: Style,
    #[serde(rename = "label")]
    _label: Option<String>,
    #[serde(rename = "role")]
    _role: Option<Role>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
enum Content {
    Box,
    Text {
        #[serde(rename = "value")]
        _value: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Container,
    Window,
    Region,
    Heading,
    Text,
    Code,
    Diff,
    Button,
    Toggle,
    Input,
    Select,
    TabList,
    Tab,
    List,
    Table,
    Tree,
    Item,
    Dialog,
    Menu,
    Progress,
    Status,
    Link,
    Splitter,
    Terminal,
    Media,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Style {
    width: Option<Dimension>,
    height: Option<Dimension>,
    padding: Option<f32>,
    background: Option<Paint>,
    text: Option<Paint>,
    #[serde(rename = "direction")]
    _direction: Option<Direction>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Dimension {
    Pixels(f32),
    Fraction(Fraction),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fraction {
    fraction: f32,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Paint {
    Rgba(#[serde(deserialize_with = "rgba")] ()),
    Palette(String),
}

fn rgba<'de, D: serde::Deserializer<'de>>(input: D) -> Result<(), D::Error> {
    <[u8; 4]>::deserialize(input).map(drop)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Row,
    Column,
}

/// Validate an untrusted scene before its storage, projection, or rendering.
/// Host commands and automation IDs are outside the static packet schema.
pub fn check_static_packet(packet: &str) -> Result<(), &'static str> {
    if packet.len() > MAX_BYTES {
        return Err("scene packet exceeds 16 KiB");
    }
    let packet: Packet = serde_json::from_str(packet).map_err(|_| "invalid static scene packet")?;
    if packet.format != FORMAT {
        return Err("unsupported scene format");
    }
    if packet.nodes.is_empty() {
        return Err("scene requires at least one node");
    }
    check_nodes(&packet.nodes, &packet.palette, 1, &mut 0)
}

fn check_nodes(
    nodes: &[Node],
    palette: &BTreeMap<String, [u8; 4]>,
    depth: usize,
    count: &mut usize,
) -> Result<(), &'static str> {
    *count += nodes.len();
    if *count > MAX_NODES || depth > MAX_DEPTH {
        return Err("scene exceeds its node count or depth limit");
    }
    for node in nodes {
        let style = &node.style;
        for dimension in [style.width.as_ref(), style.height.as_ref()]
            .into_iter()
            .flatten()
        {
            let valid = match dimension {
                Dimension::Pixels(pixels) => (0.0..=MAX_PIXELS).contains(pixels),
                Dimension::Fraction(fraction) => (0.0..=1.0).contains(&fraction.fraction),
            };
            if !valid {
                return Err("scene dimensions exceed their layout limits");
            }
        }
        if style
            .padding
            .is_some_and(|padding| !(0.0..=MAX_PIXELS).contains(&padding))
        {
            return Err("scene dimensions exceed their layout limits");
        }
        if [style.background.as_ref(), style.text.as_ref()]
            .into_iter()
            .flatten()
            .any(|paint| matches!(paint, Paint::Palette(name) if !palette.contains_key(name)))
        {
            return Err("scene uses an unknown palette color");
        }
        if !node.children.is_empty() {
            if !matches!(node.content, Content::Box) {
                return Err("only scene boxes can contain children");
            }
            check_nodes(&node.children, palette, depth + 1, count)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_packet_validates_layout_and_disallows_host_bindings() {
        let packet = |node: &str| format!(r#"{{"format":"{FORMAT}","nodes":[{node}]}}"#);
        assert!(check_static_packet(&packet(
            r#"{"content":{"kind":"box"},"style":{"direction":"column","width":{"fraction":0.5},"background":[7,8,9,255]},"children":[{"content":{"kind":"text","value":"Ready"},"role":"heading"}]}"#,
        )).is_ok());
        for node in [
            r#"{"content":{"kind":"box"},"press":"approve"}"#,
            r#"{"content":{"kind":"box"},"test_id":"external"}"#,
            r#"{"content":{"kind":"box"},"style":{"background":"unknown"}}"#,
            r#"{"content":{"kind":"box"},"style":{"width":{"fraction":1.01}}}"#,
            r#"{"content":{"kind":"box"},"style":{"padding":-1}}"#,
            r#"{"content":{"kind":"text","value":"No"},"children":[{"content":{"kind":"box"}}]}"#,
        ] {
            assert!(check_static_packet(&packet(node)).is_err(), "{node}");
        }
    }
}
