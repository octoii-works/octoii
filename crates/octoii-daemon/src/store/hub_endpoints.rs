use std::{collections::BTreeMap, fmt, io, path::Path};

use octoii_runtime::HttpsHub;
use octoii_storage::VolumeId;
use serde::{
    Deserialize, Deserializer,
    de::{Error as _, MapAccess, Visitor},
};

use super::files;

const CONFIG_FILE: &str = "hub-endpoints.json";
const CONFIG_LIMIT: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct HubEndpoints(BTreeMap<VolumeId, String>);

impl HubEndpoints {
    pub(super) fn load(private: &Path) -> io::Result<Self> {
        let config = (|| {
            let Some(bytes) = files::read(&private.join(CONFIG_FILE), CONFIG_LIMIT)? else {
                return Ok(Self::default());
            };
            serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })();
        config.map_err(|error| io::Error::new(error.kind(), format!("{CONFIG_FILE}: {error}")))
    }

    pub(super) fn transport(&self, volume: VolumeId) -> io::Result<Option<HttpsHub>> {
        self.0
            .get(&volume)
            .map(|url| HttpsHub::new(url))
            .transpose()
    }
}

impl<'de> Deserialize<'de> for HubEndpoints {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EndpointsVisitor;

        impl<'de> Visitor<'de> for EndpointsVisitor {
            type Value = HubEndpoints;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object mapping volume IDs to HTTPS /sync endpoints")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut endpoints = BTreeMap::new();
                while let Some((key, endpoint)) = map.next_entry::<String, String>()? {
                    let mut id = [0; 16];
                    if key.bytes().any(|byte| byte.is_ascii_uppercase())
                        || hex::decode_to_slice(&key, &mut id).is_err()
                    {
                        return Err(A::Error::custom(
                            "volume IDs must be exactly 32 lowercase hex digits",
                        ));
                    }
                    if !endpoint.ends_with("/sync") {
                        return Err(A::Error::custom("Hub endpoint must end in /sync"));
                    }
                    HttpsHub::new(&endpoint).map_err(A::Error::custom)?;
                    if endpoints.insert(VolumeId(id), endpoint).is_some() {
                        return Err(A::Error::custom(format!("duplicate Hub volume ID {key}")));
                    }
                }
                Ok(HubEndpoints(endpoints))
            }
        }

        deserializer.deserialize_map(EndpointsVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_configured_volume_ids_get_hub_transport() {
        let private = tempfile::tempdir().unwrap();
        let id = VolumeId([0xab; 16]);
        assert!(
            HubEndpoints::load(private.path())
                .unwrap()
                .transport(id)
                .unwrap()
                .is_none()
        );

        let config = format!(r#"{{"{}":"https://hub.example/sync"}}"#, hex::encode(id.0));
        files::publish(&private.path().join(CONFIG_FILE), config.as_bytes()).unwrap();
        let endpoints = HubEndpoints::load(private.path()).unwrap();
        assert!(endpoints.transport(id).unwrap().is_some());
        assert!(endpoints.transport(VolumeId([0xac; 16])).unwrap().is_none());
    }

    #[test]
    fn rejects_malformed_volume_ids_endpoints_and_duplicates() {
        let id = "abababababababababababababababab";
        for (key, endpoint) in [
            ("ab", "https://hub.example/sync"),
            (
                "ABABABABABABABABABABABABABABABAB",
                "https://hub.example/sync",
            ),
            (
                "gbababababababababababababababab",
                "https://hub.example/sync",
            ),
            (id, "http://hub.example/sync"),
            (id, "https://hub.example"),
            (id, "https://hub.example/other/sync"),
            (id, "https://hub.example/sync?query"),
            (id, "https://user@hub.example/sync"),
        ] {
            let json = format!(r#"{{"{key}":"{endpoint}"}}"#);
            assert!(
                serde_json::from_str::<HubEndpoints>(&json).is_err(),
                "{json}"
            );
        }
        let duplicate =
            format!(r#"{{"{id}":"https://hub.example/sync","{id}":"https://other.example/sync"}}"#);
        assert!(serde_json::from_str::<HubEndpoints>(&duplicate).is_err());
        assert!(serde_json::from_str::<HubEndpoints>("[]").is_err());
    }
}
