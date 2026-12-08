use std::{
    collections::HashMap,
    io::{self, ErrorKind},
    sync::Mutex,
};

use octoii_core::secrets::Redacted;
use rand::{RngCore as _, rngs::OsRng};

use super::{CredentialKey, CredentialStore};
use crate::profile::keys;

const PREFIX: &[u8] = b"octoii-test-credential-v1:";

/// Test custody with opaque on-disk references and secrets held by this instance.
#[derive(Default)]
pub struct MemoryCredentialStore {
    secrets: Mutex<HashMap<[u8; 16], Redacted<Vec<u8>>>>,
}

impl MemoryCredentialStore {
    fn reference(record: &[u8]) -> io::Result<[u8; 16]> {
        record
            .strip_prefix(PREFIX)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "invalid test credential reference")
            })
    }

    fn discard(&self, record: &[u8]) -> io::Result<()> {
        self.secrets
            .lock()
            .unwrap()
            .remove(&Self::reference(record)?);
        Ok(())
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn load(&self, key: CredentialKey<'_>) -> io::Result<Option<Redacted<Vec<u8>>>> {
        let Some(record) = keys::read_record(key)? else {
            return Ok(None);
        };
        let reference = record.with(|bytes| Self::reference(bytes))?;
        self.secrets
            .lock()
            .unwrap()
            .get(&reference)
            .cloned()
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::PermissionDenied,
                    "credential belongs to a different store",
                )
            })
    }

    fn store(&self, key: CredentialKey<'_>, secret: &Redacted<Vec<u8>>) -> io::Result<()> {
        keys::write_record(
            key,
            || {
                let mut reference = [0; 16];
                OsRng.fill_bytes(&mut reference);
                self.secrets
                    .lock()
                    .unwrap()
                    .insert(reference, secret.clone());
                Ok(Redacted::new([PREFIX, &reference].concat()))
            },
            |record| self.discard(record),
        )
    }

    fn delete(&self, key: CredentialKey<'_>) -> io::Result<()> {
        if let Some(record) = keys::read_record(key)? {
            record.with(|bytes| self.discard(bytes))?;
        }
        keys::delete_record(key)
    }
}
