//! Fixed-width identifiers keeping compact native binary bytes in CBOR and lowercase hex in JSON.

use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($name:ident, $width:literal) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(pub [u8; $width]);

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                for byte in &self.0 {
                    write!(formatter, "{byte:02x}")?;
                }
                Ok(())
            }
        }

        impl std::str::FromStr for $name {
            type Err = hex::FromHexError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let mut id = [0; $width];
                hex::decode_to_slice(value, &mut id)?;
                Ok(Self(id))
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if serializer.is_human_readable() {
                    serializer.collect_str(self)
                } else {
                    serializer.serialize_bytes(&self.0)
                }
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct IdVisitor;

                impl<'de> serde::de::Visitor<'de> for IdVisitor {
                    type Value = $name;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        write!(
                            f,
                            concat!(
                                "fixed-width ",
                                stringify!($width),
                                "-byte binary or lowercase hex ",
                                stringify!($name)
                            )
                        )
                    }

                    fn visit_str<E: serde::de::Error>(self, hex: &str) -> Result<Self::Value, E> {
                        if hex.len() != 2 * $width
                            || !hex
                                .bytes()
                                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                        {
                            return Err(E::custom(concat!(
                                "expected lowercase fixed-width hexadecimal ",
                                stringify!($name)
                            )));
                        }
                        hex.parse().map_err(E::custom)
                    }

                    fn visit_bytes<E: serde::de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
                        let arr: [u8; $width] = bytes.try_into().map_err(|_| {
                            E::invalid_length(
                                bytes.len(),
                                &concat!("fixed-width ", stringify!($width), "-byte ", stringify!($name)),
                            )
                        })?;
                        Ok($name(arr))
                    }
                }

                if deserializer.is_human_readable() {
                    deserializer.deserialize_any(IdVisitor)
                } else {
                    deserializer.deserialize_bytes(IdVisitor)
                }
            }
        }
    };
}

pub(crate) use id_type;

id_type!(SessionId, 16);
id_type!(ProcId, 16);
id_type!(AskId, 16);
id_type!(QueueItemId, 16);
id_type!(NodeId, 32);

/// Generation-pinned handle for a single live `Proc` instance.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct ProcInstance {
    pub proc_id: ProcId,
    pub instance_gen: u64,
}

impl NodeId {
    pub fn from_verifying_key(key: &ed25519_dalek::VerifyingKey) -> Self {
        Self::from_verification_bytes(key.to_bytes())
    }

    pub const fn from_verification_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn matches_verifying_key(self, key: &ed25519_dalek::VerifyingKey) -> bool {
        self == Self::from_verifying_key(key)
    }

    pub fn verifying_key(
        self,
    ) -> Result<ed25519_dalek::VerifyingKey, ed25519_dalek::SignatureError> {
        ed25519_dalek::VerifyingKey::from_bytes(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use crate::{AskId, NodeId, ProcId, QueueItemId, SessionId};

    #[test]
    fn ids_use_fixed_lowercase_hex_and_fixed_raw_binary() {
        macro_rules! assert_id {
            ($id:ident, $width:literal) => {
                let raw = [0xae; $width];
                let id = $id(raw);
                let hex = format!("\"{}\"", "ae".repeat($width));
                assert_eq!(serde_json::to_string(&id).unwrap(), hex);
                assert_eq!(serde_json::from_str::<$id>(&hex).unwrap(), id);
                assert!(serde_json::from_str::<$id>(&hex.to_uppercase()).is_err());
                assert!(serde_json::from_str::<$id>("\"aa\"").is_err());
                assert!(serde_json::from_value::<$id>(serde_json::json!(raw)).is_err());
                let mut cbor = Vec::new();
                ciborium::into_writer(&id, &mut cbor).unwrap();
                // Native CBOR byte string: 1-2 byte header + raw fixed-width bytes.
                assert!(cbor.len() <= $width + 2);
                let decoded: $id = ciborium::from_reader(cbor.as_slice()).unwrap();
                assert_eq!(decoded, id);
            };
        }
        assert_id!(NodeId, 32);
        assert_id!(SessionId, 16);
        assert_id!(ProcId, 16);
        assert_id!(AskId, 16);
        assert_id!(QueueItemId, 16);
    }
}
