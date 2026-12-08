//! Profile-local immutable credential slots, bound to the full admitted server declaration.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use octoii_core::secrets::Redacted;
use octoii_protocol::config::{McpServer, SecretRef};
use octoii_runtime::{
    HostClock,
    profile::{CredentialKey, CredentialStore},
};
use serde_json::Value;
use subtle::ConstantTimeEq;
use tokio::time::{Instant, timeout_at};

use super::{Admission, McpError, McpTarget, Result, TIMEOUT};

const MAX_SECRET_BYTES: usize = 4096;
const MAX_TOTAL_SECRET_BYTES: usize = 32 * 1024;

#[derive(Clone)]
pub(super) struct CredentialVault {
    directory: Arc<PathBuf>,
    clock: HostClock,
    store: Arc<dyn CredentialStore>,
    serialize: Arc<Mutex<()>>,
}

pub(super) struct LoadedSecrets(BTreeMap<String, Redacted<Vec<u8>>>);

impl LoadedSecrets {
    pub(super) fn fields(&self) -> impl Iterator<Item = (&str, &Redacted<Vec<u8>>)> {
        self.0.iter().map(|(field, value)| (field.as_str(), value))
    }

    pub(super) fn contains_in(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.contains(text),
            Value::Array(values) => values.iter().any(|value| self.contains_in(value)),
            Value::Object(values) => values
                .iter()
                .any(|(key, value)| self.contains(key) || self.contains_in(value)),
            Value::Number(value) => self.contains(&value.to_string()),
            _ => false,
        }
    }

    fn contains(&self, text: &str) -> bool {
        self.0.values().any(|secret| {
            secret
                .with(|bytes| std::str::from_utf8(bytes).is_ok_and(|needle| text.contains(needle)))
        })
    }
}

impl CredentialVault {
    pub(super) fn new(
        directory: PathBuf,
        store: Arc<dyn CredentialStore>,
        clock: HostClock,
    ) -> Self {
        Self {
            directory: Arc::new(directory),
            clock,
            store,
            serialize: Arc::new(Mutex::new(())),
        }
    }

    pub(super) fn overlaps_profile(&self, workspace: &Path) -> bool {
        self.directory.starts_with(workspace) || workspace.starts_with(self.directory.as_path())
    }

    pub(super) async fn put(
        &self,
        target: McpTarget<'_>,
        reference: &SecretRef,
        value: Redacted<Vec<u8>>,
        admission: Admission,
    ) -> Result<()> {
        check_reference(target, reference)?;
        validate_value(&value)?;
        let name = slot_name(target, reference)?;
        self.operate(
            admission,
            self.clock.monotonic_now() + TIMEOUT,
            move |vault| {
                let key = vault.key(&name)?;
                vault
                    .store
                    .store(key, &value)
                    .map_err(|_| McpError::Secret)?;
                let actual = vault
                    .store
                    .load(key)
                    .map_err(|_| McpError::Secret)?
                    .ok_or(McpError::Secret)?;
                if actual.with(|actual| value.with(|wanted| actual.ct_eq(wanted).into())) {
                    Ok(())
                } else {
                    Err(McpError::SecretConflict)
                }
            },
        )
        .await
    }

    pub(super) async fn remove(
        &self,
        target: McpTarget<'_>,
        reference: &SecretRef,
        admission: Admission,
        committed: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        check_reference(target, reference)?;
        let name = slot_name(target, reference)?;
        self.operate(
            admission,
            self.clock.monotonic_now() + TIMEOUT,
            move |vault| {
                vault
                    .store
                    .delete(vault.key(&name)?)
                    .map_err(|_| McpError::Secret)?;
                committed();
                Ok(())
            },
        )
        .await
    }

    pub(super) async fn load(
        &self,
        target: McpTarget<'_>,
        admission: Admission,
        deadline: Instant,
    ) -> Result<LoadedSecrets> {
        if references(target.spec).is_empty() {
            return Ok(LoadedSecrets(BTreeMap::new()));
        }
        let names = references(target.spec)
            .iter()
            .map(|(field, reference)| Ok((field.clone(), slot_name(target, reference)?)))
            .collect::<Result<Vec<_>>>()?;
        self.operate(admission, deadline, move |vault| {
            let mut loaded: BTreeMap<String, Redacted<Vec<u8>>> = BTreeMap::new();
            let mut fields = BTreeMap::new();
            let mut total = 0;
            for (field, slot) in names {
                let value = if let Some(value) = loaded.get(&slot) {
                    value.clone()
                } else {
                    let value = vault
                        .store
                        .load(vault.key(&slot)?)
                        .map_err(|_| McpError::Secret)?
                        .ok_or(McpError::Secret)?;
                    validate_value(&value)?;
                    loaded.insert(slot, value.clone());
                    value
                };
                total += value.with(Vec::len);
                if total > MAX_TOTAL_SECRET_BYTES {
                    return Err(McpError::Limit);
                }
                fields.insert(field, value);
            }
            Ok(LoadedSecrets(fields))
        })
        .await
    }

    fn key<'a>(&'a self, name: &'a str) -> Result<CredentialKey<'a>> {
        CredentialKey::named(&self.directory, name).map_err(|_| McpError::Secret)
    }

    async fn operate<T: Send + 'static>(
        &self,
        admission: Admission,
        deadline: Instant,
        operation: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let vault = self.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _admission = admission;
            let _guard = vault.serialize.lock().map_err(|_| McpError::Secret)?;
            if vault.clock.monotonic_now() >= deadline {
                return Err(McpError::Timeout);
            }
            operation(&vault)
        });
        timeout_at(deadline, task)
            .await
            .map_err(|_| McpError::Timeout)?
            .map_err(|_| McpError::Secret)?
    }
}

fn references(spec: &McpServer) -> &BTreeMap<String, SecretRef> {
    match spec {
        McpServer::Stdio { env, .. } => env,
        McpServer::StreamableHttp { headers, .. } => headers,
    }
}

fn check_reference(target: McpTarget<'_>, reference: &SecretRef) -> Result<()> {
    target
        .spec
        .validate()
        .map_err(|_| McpError::InvalidServer)?;
    if references(target.spec)
        .values()
        .any(|declared| declared == reference)
    {
        Ok(())
    } else {
        Err(McpError::UndeclaredSecret)
    }
}

fn validate_value(value: &Redacted<Vec<u8>>) -> Result<()> {
    if value.with(|bytes| {
        !bytes.is_empty()
            && bytes.len() <= MAX_SECRET_BYTES
            && !bytes.contains(&0)
            && std::str::from_utf8(bytes).is_ok()
    }) {
        Ok(())
    } else {
        Err(McpError::InvalidSecret)
    }
}

fn slot_name(target: McpTarget<'_>, reference: &SecretRef) -> Result<String> {
    let server = super::sessions::declaration(target)?;
    let mut hash = blake3::Hasher::new_derive_key("octoii/v1/mcp-credential");
    hash.update(&server);
    hash.update(reference.key().as_bytes());
    Ok(format!("mcp-{}.v1", hash.finalize().to_hex()))
}
