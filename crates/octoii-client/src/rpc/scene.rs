//! Resource limits and host policy for an untrusted static ScenePacket.

use serde_json::Value;

const MAX_BYTES: usize = 16 * 1024;
const MAX_NODES: usize = 256;
const MAX_DEPTH: usize = 24;
const MAX_PIXELS: f64 = 16_384.0;

/// Enforces host policy before Octara parses and lowers the packet.
pub fn check_static_packet(packet: &str) -> Result<(), &'static str> {
    if packet.len() > MAX_BYTES {
        return Err("scene packet exceeds 16 KiB");
    }
    let packet: Value = serde_json::from_str(packet).map_err(|_| "invalid scene JSON")?;
    let roots = packet["nodes"]
        .as_array()
        .filter(|roots| !roots.is_empty())
        .ok_or("scene requires at least one node")?;
    let mut count = 0;
    check_nodes(roots, 1, &mut count)
}

fn check_nodes(nodes: &[Value], depth: usize, count: &mut usize) -> Result<(), &'static str> {
    *count += nodes.len();
    if *count > MAX_NODES || depth > MAX_DEPTH {
        return Err("scene exceeds its node count or depth limit");
    }
    for node in nodes {
        if !node["press"].is_null() || !node["test_id"].is_null() {
            return Err("scene cannot declare host commands or automation IDs");
        }
        let style = &node["style"];
        for dimension in [&style["height"], &style["width"], &style["padding"]] {
            if dimension.as_f64().is_some_and(|v| v > MAX_PIXELS)
                || dimension["fraction"].as_f64().is_some_and(|v| v > 1.0)
            {
                return Err("scene dimensions exceed their layout limits");
            }
        }
        if let Some(children) = node["children"]
            .as_array()
            .filter(|nodes| !nodes.is_empty())
        {
            if node["content"]["kind"] != "box" {
                return Err("only scene boxes can contain children");
            }
            check_nodes(children, depth + 1, count)?;
        }
    }
    Ok(())
}
