//! Fixed-width identifiers keep their raw binary representation in Postcard.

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
                    self.0.serialize(serializer)
                }
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                if deserializer.is_human_readable() {
                    let hex = std::borrow::Cow::<'de, str>::deserialize(deserializer)?;
                    if hex.len() != 2 * $width
                        || !hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        return Err(serde::de::Error::custom(concat!(
                            "expected lowercase fixed-width hexadecimal ",
                            stringify!($name)
                        )));
                    }
                    hex.parse().map_err(serde::de::Error::custom)
                } else {
                    <[u8; $width]>::deserialize(deserializer).map(Self)
                }
            }
        }
    };
}

pub(crate) use id_type;

id_type!(WorkspaceId, 16);
id_type!(SessionId, 16);
id_type!(ProcId, 16);
id_type!(HostId, 32);

impl HostId {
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
    use crate::{BlockId, DispatchId, HostId, ProcId, SessionId, WorkspaceId};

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
                assert_eq!(postcard::to_allocvec(&id).unwrap(), raw);
                let (decoded, tail) = postcard::take_from_bytes::<$id>(&raw).unwrap();
                assert_eq!(decoded, id);
                assert!(tail.is_empty());
            };
        }
        assert_id!(HostId, 32);
        assert_id!(SessionId, 16);
        assert_id!(ProcId, 16);
        assert_id!(WorkspaceId, 16);
        assert_id!(BlockId, 16);
        assert_id!(DispatchId, 16);
    }
}
