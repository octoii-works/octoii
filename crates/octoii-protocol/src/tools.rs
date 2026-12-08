//! Tool identities, caller masks, and registry descriptors.

use std::{collections::BTreeSet, fmt, ops::BitOr, str::FromStr};

use octoii_core::Capability;
use serde::{Deserialize, Serialize};

pub const MAX_TOOL_ID_BYTES: usize = 128;
pub(crate) const MAX_IDENTIFIER_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("invalid tool or provider identifier")]
pub struct IdentifierError;

pub(crate) fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_IDENTIFIER_BYTES
        && value.as_bytes()[0].is_ascii_lowercase()
        && value
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'-' | b'_'))
}

fn valid_tool_id(value: &str) -> bool {
    value.len() <= MAX_TOOL_ID_BYTES
        && value.contains('.')
        && value.split('.').all(valid_identifier)
}

macro_rules! identifier {
    ($name:ident, $validate:ident) => {
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdentifierError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if !$validate(&value) {
                    return Err(IdentifierError);
                }
                Ok(Self(value))
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl FromStr for $name {
            type Err = IdentifierError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                if !$validate(value) {
                    return Err(IdentifierError);
                }
                Ok(Self(value.to_owned()))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, format: &mut fmt::Formatter<'_>) -> fmt::Result {
                format.write_str(&self.0)
            }
        }
    };
}

identifier!(ToolId, valid_tool_id);
identifier!(McpServerId, valid_identifier);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("unknown tool caller role")]
pub struct CallerMaskError;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct CallerMask(u8);

impl CallerMask {
    pub const HUMAN: Self = Self(1);
    pub const AGENT: Self = Self(2);
    pub const SYSTEM: Self = Self(4);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for CallerMask {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl TryFrom<u8> for CallerMask {
    type Error = CallerMaskError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if (Self::HUMAN | Self::AGENT | Self::SYSTEM).contains(Self(value)) {
            Ok(Self(value))
        } else {
            Err(CallerMaskError)
        }
    }
}

impl From<CallerMask> for u8 {
    fn from(mask: CallerMask) -> Self {
        mask.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
    Builtin,
    Mcp(McpServerId),
}

pub type JsonSchema = serde_json::Value;
pub type CapabilitySet = BTreeSet<Capability>;

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptor {
    pub id: ToolId,
    pub title: String,
    pub description: String,
    pub source: ToolSource,
    pub callers: CallerMask,
    pub required_caps: CapabilitySet,
    pub input_schema: JsonSchema,
    pub output_schema: JsonSchema,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum ToolRequest {
    Search {
        session: Option<octoii_core::SessionId>,
        query: String,
    },
    Run {
        session: Option<octoii_core::SessionId>,
        tool: ToolId,
        arguments_json: String,
    },
    McpList {
        workspace: Option<octoii_core::WorkspaceId>,
    },
    McpSecret {
        workspace: Option<octoii_core::WorkspaceId>,
        server: McpServerId,
        reference: crate::config::SecretRef,
        value: Option<crate::settings::ProviderKey>,
    },
}

impl fmt::Debug for ToolRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Search { .. } => "Search",
            Self::Run { .. } => "Run([redacted arguments])",
            Self::McpList { .. } => "McpList",
            Self::McpSecret { .. } => "McpSecret([redacted])",
        })
    }
}

/// JSON stays a string on the Postcard wire so tool schemas retain arbitrary JSON types.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolResponse {
    pub json: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_require_qualified_canonical_segments() {
        for name in ["proc.spawn", "mcp.github.list_prs"] {
            assert_eq!(name.parse::<ToolId>().unwrap().as_str(), name);
        }
        for name in [
            "",
            "spawn",
            "mcp..spawn",
            "proc.Spawn",
            "proc.*",
            "proc/spawn",
            "proc.spawn.",
        ] {
            assert!(name.parse::<ToolId>().is_err());
        }
    }

    #[test]
    fn caller_masks_preserve_known_bits_and_reject_unknown_roles() {
        let callers = CallerMask::AGENT | CallerMask::HUMAN;
        assert!(callers.contains(CallerMask::AGENT));
        assert!(!callers.contains(CallerMask::SYSTEM));
        assert_eq!(postcard::to_stdvec(&callers).unwrap(), [3]);
        assert!(postcard::from_bytes::<CallerMask>(&[8]).is_err());
    }
}
