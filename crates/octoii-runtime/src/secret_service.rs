use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    catalog::McpTransport,
    driver::{DriverBinding, HarnessInstanceRef},
    secrets::{SecretRefDescriptor, collection_id, secrets_scope_id},
};
use octoii_ext_std::{
    Error, IssuedSecretRef, Result, SecretConsumer, SecretGrantSource, SecretHost,
    mcp::HttpMcpClient,
};
use serde_json::Value;
use siphon_durable::Clock;
use siphon_store::ScopeId;

use crate::{
    LocalProfile,
    services::{bearer_header, mcp_http_endpoint},
};

const GRANT_LIFETIME_MS: u64 = 5 * 60 * 1000;
const MAX_GRANTS: usize = 128;

#[derive(Clone, Eq, PartialEq)]
struct Origin {
    thread: ScopeId,
    instance: Option<HarnessInstanceRef>,
}

struct Grant {
    effect: DispatchId,
    origin: Origin,
    label: Option<String>,
    collection: Option<[u8; 32]>,
    purpose: String,
    consumer: SecretConsumer,
    expires_ms: u64,
}

/// Active and consumed grants live only on the node that issued them.
#[derive(Default)]
pub(crate) struct SecretGrants(RefCell<BTreeMap<String, Grant>>);

impl SecretGrants {
    fn issue(&self, grant: Grant, now_ms: u64) -> Result<IssuedSecretRef> {
        let mut active = self.0.borrow_mut();
        active.retain(|_, grant| now_ms < grant.expires_ms);
        if let Some((secret_ref, old)) = active
            .iter()
            .find(|(_, old)| old.effect == grant.effect && old.origin == grant.origin)
        {
            if old.label.is_none()
                || old.label != grant.label
                || old.collection != grant.collection
                || old.purpose != grant.purpose
                || old.consumer != grant.consumer
            {
                return Err(invalid_grant());
            }
            return Ok(IssuedSecretRef {
                secret_ref: secret_ref.clone(),
                expires_ms: old.expires_ms,
            });
        }
        if active.len() >= MAX_GRANTS {
            return Err(Error::Denied("too many recent secret grants".into()));
        }
        let secret_ref = format!("secret:grant.{}", hex::encode(rand::random::<[u8; 32]>()));
        let expires_ms = grant.expires_ms;
        active.insert(secret_ref.clone(), grant);
        Ok(IssuedSecretRef {
            secret_ref,
            expires_ms,
        })
    }

    fn consume(
        &self,
        secret_ref: &str,
        origin: &Origin,
        purpose: &str,
        consumer: &SecretConsumer,
        now_ms: u64,
    ) -> Result<(String, Option<[u8; 32]>)> {
        let mut grants = self.0.borrow_mut();
        let grant = grants
            .get_mut(secret_ref)
            .filter(|grant| {
                now_ms < grant.expires_ms
                    && grant.origin == *origin
                    && grant.purpose == purpose
                    && grant.consumer == *consumer
            })
            .ok_or_else(invalid_grant)?;
        Ok((
            grant.label.take().ok_or_else(invalid_grant)?,
            grant.collection,
        ))
    }
}

fn invalid_grant() -> Error {
    Error::Denied("secret grant is invalid, expired, or used".into())
}

pub(crate) struct ProfileSecrets {
    profile: Rc<LocalProfile>,
    grants: Rc<SecretGrants>,
    hub: Option<crate::HubClient>,
    origin: Origin,
}

impl ProfileSecrets {
    pub(crate) fn new(
        profile: Rc<LocalProfile>,
        grants: Rc<SecretGrants>,
        thread: ScopeId,
        binding: &DriverBinding,
        hub: Option<crate::HubClient>,
    ) -> Self {
        let instance = match binding {
            DriverBinding::OctoiiNative => None,
            DriverBinding::External { instance, .. } => Some(instance.clone()),
        };
        Self {
            profile,
            grants,
            hub,
            origin: Origin { thread, instance },
        }
    }

    async fn check_consumer(&self, consumer: &SecretConsumer) -> Result<()> {
        if self
            .origin
            .instance
            .as_ref()
            .is_some_and(|instance| instance.host != self.profile.device_id())
        {
            return Err(invalid_grant());
        }
        let available = self
            .profile
            .mcp_servers()
            .await
            .map_err(|_| Error::Denied("credential consumer is unavailable".into()))?;
        if let Some(config) = available.get(consumer.server())
            && let McpTransport::Http { endpoint, .. } = &config.transport
            && let Ok(endpoint) = mcp_http_endpoint(endpoint)
            && endpoint == *consumer.endpoint()
            && endpoint.scheme() == "https"
            && endpoint.query().is_none()
            && endpoint.fragment().is_none()
        {
            return Ok(());
        }
        Err(Error::Denied(
            "credential consumer changed or is unavailable".into(),
        ))
    }

    async fn names(&self) -> Result<Vec<String>> {
        self.profile
            .secret_names()
            .await
            .map_err(|_| Error::Denied("the local credential vault is unavailable".into()))
    }
}

#[async_trait::async_trait(?Send)]
impl SecretHost for ProfileSecrets {
    async fn refs(&self) -> Result<Vec<SecretRefDescriptor>> {
        let scope = secrets_scope_id(self.profile.authority_id());
        Ok(self
            .names()
            .await?
            .into_iter()
            .map(|label| {
                let mut hash = blake3::Hasher::new_derive_key("octoii/v4/secret-reference");
                hash.update(&scope.0);
                hash.update(label.as_bytes());
                SecretRefDescriptor {
                    id: format!("secret:{}", hash.finalize().to_hex()),
                    label,
                }
            })
            .collect())
    }

    async fn issue(
        &self,
        effect: DispatchId,
        label: String,
        purpose: String,
        consumer: SecretConsumer,
        source: SecretGrantSource,
    ) -> Result<IssuedSecretRef> {
        self.check_consumer(&consumer).await?;
        let collection = match source {
            SecretGrantSource::Existing => None,
            SecretGrantSource::Collected {
                request_digest,
                signer,
            } => Some(collection_id(self.origin.thread, request_digest, signer)),
        };
        if let Some(collection) = collection {
            self.profile
                .finalize_collected_secret(&label, collection, self.hub.as_ref())
                .await
                .map_err(|error| match error {
                    crate::Error::SecretLabelTaken => {
                        Error::Denied("this vault label is already in use".into())
                    }
                    _ => Error::Denied("the collected credential is unavailable".into()),
                })?;
        } else if !self
            .profile
            .has_credential(&label)
            .await
            .map_err(|_| invalid_grant())?
        {
            return Err(Error::Missing("requested vault key"));
        }
        let now_ms = self.profile.clock().now_ms();
        self.grants.issue(
            Grant {
                effect,
                origin: self.origin.clone(),
                label: Some(label),
                collection,
                purpose,
                consumer,
                expires_ms: now_ms.saturating_add(GRANT_LIFETIME_MS),
            },
            now_ms,
        )
    }

    async fn call(
        &self,
        secret_ref: &str,
        purpose: &str,
        consumer: &SecretConsumer,
        arguments: Value,
    ) -> Result<()> {
        self.check_consumer(consumer).await?;
        let (label, collection) = self.grants.consume(
            secret_ref,
            &self.origin,
            purpose,
            consumer,
            self.profile.clock().now_ms(),
        )?;
        let value = self
            .profile
            .secret(&label)
            .await
            .map_err(|_| Error::Denied("the local credential vault is unavailable".into()))?
            .filter(|record| collection.is_none() || record.collection == collection)
            .ok_or(Error::Missing("approved vault key"))?;
        let headers = bearer_header(&value.value).map_err(|_| {
            Error::Denied("the approved key is not a valid bearer credential".into())
        })?;
        HttpMcpClient::new(consumer.endpoint().clone(), headers)
            .map_err(|_| Error::Denied("credential consumer is unavailable".into()))?
            .call_with_secret(consumer.tool(), arguments)
            .await
    }
}

#[cfg(test)]
mod tests {
    use octoii_core::{catalog::McpConfig, driver::HarnessDriverKind};
    use reqwest::Url;
    use siphon_store::DeviceId;

    use super::*;

    #[tokio::test]
    async fn secret_request_uses_vault_metadata_and_rejects_reconfigured_consumer() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Rc::new(LocalProfile::init(dir.path()).await.unwrap());
        let configure = |endpoint: &str| McpConfig {
            transport: McpTransport::Http {
                endpoint: endpoint.into(),
                bearer_secret: None,
            },
        };
        let endpoint = "https://service.example/mcp";
        profile
            .set_mcp("fixture", &configure(endpoint))
            .await
            .unwrap();
        profile
            .set_secret("fixture", "sentinel-vault-value".into())
            .await
            .unwrap();
        let host = ProfileSecrets::new(
            Rc::clone(&profile),
            Rc::default(),
            ScopeId([1; 16]),
            &DriverBinding::OctoiiNative,
            None,
        );
        let consumer =
            SecretConsumer::new("fixture", "publish", Url::parse(endpoint).unwrap()).unwrap();
        let descriptors = host.refs().await.unwrap();
        assert_eq!(descriptors[0].label, "fixture");
        assert!(
            host.issue(
                DispatchId([1; 16]),
                "missing".into(),
                "fixture purpose".into(),
                consumer.clone(),
                SecretGrantSource::Existing,
            )
            .await
            .is_err()
        );
        let grant = host
            .issue(
                DispatchId([2; 16]),
                "fixture".into(),
                "fixture purpose".into(),
                consumer.clone(),
                SecretGrantSource::Existing,
            )
            .await
            .unwrap();
        assert_ne!(grant.secret_ref, descriptors[0].id);
        let result = serde_json::to_string(&grant).unwrap();
        assert!(!result.contains("sentinel-vault-value"));
        assert!(!result.contains("fixture"));

        profile
            .set_mcp("fixture", &configure("https://other.example/mcp"))
            .await
            .unwrap();
        let error = host
            .call(
                &grant.secret_ref,
                "fixture purpose",
                &consumer,
                serde_json::json!({}),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("consumer changed"));
    }

    #[tokio::test]
    async fn collect_new_requires_the_exact_request_and_commits_only_one_label() {
        let directory = tempfile::tempdir().unwrap();
        let profile = Rc::new(LocalProfile::init(directory.path()).await.unwrap());
        let endpoint = "https://service.example/mcp";
        profile
            .set_mcp(
                "fixture",
                &McpConfig {
                    transport: McpTransport::Http {
                        endpoint: endpoint.into(),
                        bearer_secret: None,
                    },
                },
            )
            .await
            .unwrap();
        let thread = ScopeId([5; 16]);
        let grants = Rc::new(SecretGrants::default());
        let host = ProfileSecrets::new(
            profile.clone(),
            grants.clone(),
            thread,
            &DriverBinding::OctoiiNative,
            None,
        );
        let consumer =
            SecretConsumer::new("fixture", "publish", Url::parse(endpoint).unwrap()).unwrap();
        let request = [10; 32];
        let cancelled = collection_id(thread, request, DeviceId([9; 32]));
        let collection = collection_id(thread, request, profile.device_id());
        let value = "fixture-collected-sentinel";
        profile
            .stage_collected_secret("new", cancelled, "abandoned".into())
            .await
            .unwrap();
        profile
            .stage_collected_secret("new", collection, value.into())
            .await
            .unwrap();
        profile
            .stage_collected_secret("new", collection, value.into())
            .await
            .unwrap();
        assert!(
            profile
                .stage_collected_secret("new", collection, "changed".into())
                .await
                .is_err()
        );
        assert!(host.refs().await.unwrap().is_empty());
        assert!(profile.secret("new").await.unwrap().is_none());
        let issue = |effect, digest, signer| {
            host.issue(
                DispatchId([effect; 16]),
                "new".into(),
                "publish once".into(),
                consumer.clone(),
                SecretGrantSource::Collected {
                    request_digest: digest,
                    signer,
                },
            )
        };
        assert!(issue(4, [99; 32], profile.device_id()).await.is_err());
        let first = issue(4, request, profile.device_id()).await.unwrap();
        assert_eq!(
            issue(4, request, profile.device_id())
                .await
                .unwrap()
                .secret_ref,
            first.secret_ref
        );
        assert!(issue(5, request, DeviceId([9; 32])).await.is_err());
        assert!(matches!(
            profile
                .stage_collected_secret("new", [8; 32], "replacement".into())
                .await,
            Err(crate::Error::SecretLabelTaken)
        ));
        assert_eq!(
            profile.secret("new").await.unwrap().unwrap().value,
            value.into()
        );
        assert_eq!(host.refs().await.unwrap()[0].label, "new");
        assert!(!serde_json::to_string(&first).unwrap().contains(value));
        let now = profile.clock().now_ms();
        assert_eq!(
            grants
                .consume(
                    &first.secret_ref,
                    &host.origin,
                    "publish once",
                    &consumer,
                    now
                )
                .unwrap(),
            ("new".into(), Some(collection))
        );
        assert!(issue(4, request, profile.device_id()).await.is_err());
    }

    #[test]
    fn secret_grants_bind_thread_instance_host_consumer_and_purpose_and_consume_once() {
        let host = SecretGrants::default();
        let peer = SecretGrants::default();
        let origin = Origin {
            thread: ScopeId([1; 16]),
            instance: Some(HarnessInstanceRef {
                driver: HarnessDriverKind::Codex,
                host: DeviceId([2; 32]),
                instance_id: "fixture".into(),
            }),
        };
        let consumer = SecretConsumer::new(
            "fixture",
            "post",
            Url::parse("https://service.example/mcp").unwrap(),
        )
        .unwrap();
        let grant = |expires_ms| Grant {
            effect: DispatchId([3; 16]),
            origin: origin.clone(),
            label: Some("fixture vault key".into()),
            collection: None,
            purpose: "Publish one fixture".into(),
            consumer: consumer.clone(),
            expires_ms,
        };

        let first = host.issue(grant(20), 5).unwrap();
        let repeated = host.issue(grant(25), 10).unwrap();
        assert_eq!(first.secret_ref, repeated.secret_ref);
        assert_eq!(repeated.expires_ms, 20);
        let secret_ref = &first.secret_ref;
        let purpose = "Publish one fixture";
        assert!(
            peer.consume(secret_ref, &origin, purpose, &consumer, 10)
                .is_err()
        );
        let other_thread = Origin {
            thread: ScopeId([4; 16]),
            ..origin.clone()
        };
        assert!(
            host.consume(secret_ref, &other_thread, purpose, &consumer, 10)
                .is_err()
        );
        let other_instance = Origin {
            instance: Some(HarnessInstanceRef {
                instance_id: "other".into(),
                ..origin.instance.clone().unwrap()
            }),
            ..origin.clone()
        };
        assert!(
            host.consume(secret_ref, &other_instance, purpose, &consumer, 10)
                .is_err()
        );
        let other_tool =
            SecretConsumer::new("fixture", "read", consumer.endpoint().clone()).unwrap();
        assert!(
            host.consume(secret_ref, &origin, purpose, &other_tool, 10)
                .is_err()
        );
        let changed_destination = SecretConsumer::new(
            "fixture",
            "post",
            Url::parse("https://service.example/new").unwrap(),
        )
        .unwrap();
        assert!(
            host.consume(secret_ref, &origin, purpose, &changed_destination, 10)
                .is_err()
        );
        assert!(
            host.consume(secret_ref, &origin, "Other purpose", &consumer, 10)
                .is_err()
        );
        assert!(
            host.consume(secret_ref, &origin, purpose, &consumer, 20)
                .is_err()
        );
        assert_eq!(
            host.consume(secret_ref, &origin, purpose, &consumer, 19)
                .unwrap(),
            ("fixture vault key".into(), None)
        );
        assert!(
            host.consume(secret_ref, &origin, purpose, &consumer, 19)
                .is_err()
        );
        assert!(host.issue(grant(30), 19).is_err());
    }
}
