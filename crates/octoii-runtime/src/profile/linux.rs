//! Linux profile custody. The wrapping key enters the daemon through its bootstrap only.

use base64::{Engine, engine::general_purpose::STANDARD};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use rand::{RngCore, rngs::OsRng};
use std::{
    io::{self, Write},
    path::Path,
    process::{Command, Stdio},
};
use zeroize::Zeroizing;

use octoii_core::secrets::Redacted;

use super::{CredentialKey, CredentialStore, keys};

pub const SYSTEMD_PROFILE_KEY: &str = "octoii-profile-key";
const RPC_KEY: &str = "octoii-local-rpc";
const FORMAT: &[u8] = b"octoii-linux-profile-v1:";

/// Linux custody for a resident profile or an RPC-only client.
pub struct OsCredentialStore {
    wrapping_key: Option<Zeroizing<[u8; 32]>>,
}

impl OsCredentialStore {
    pub fn unlocked(key: Zeroizing<[u8; 32]>) -> Self {
        Self {
            wrapping_key: Some(key),
        }
    }

    /// Access only to the native user-scoped RPC credential.
    pub fn rpc_only() -> Self {
        Self { wrapping_key: None }
    }

    pub fn verify_profile(&self, directory: &Path) -> io::Result<()> {
        for key in [
            CredentialKey::identity(directory),
            CredentialKey::authority(directory),
        ] {
            self.load(key)?.ok_or_else(missing)?;
        }
        Ok(())
    }

    fn wrapping_key(&self) -> io::Result<&[u8; 32]> {
        self.wrapping_key.as_deref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "Linux profile is locked")
        })
    }
}

pub fn check_encrypted_profile(directory: &Path) -> io::Result<()> {
    for key in [
        CredentialKey::identity(directory),
        CredentialKey::authority(directory),
    ] {
        let record = keys::read_record(key)?.ok_or_else(missing)?;
        if !record.with(|record| record.starts_with(FORMAT)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Linux resident service requires an encrypted profile",
            ));
        }
    }
    Ok(())
}

fn missing() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "Linux profile credential is missing",
    )
}

impl CredentialStore for OsCredentialStore {
    fn load(&self, key: CredentialKey<'_>) -> io::Result<Option<Redacted<Vec<u8>>>> {
        let open = if key.is_host() {
            None
        } else {
            Some(self.wrapping_key()?)
        };
        let Some(record) = keys::read_record(key)? else {
            return Ok(None);
        };
        let secret = record.with(|bytes| match open {
            Some(wrapping_key) => decode(wrapping_key, bytes),
            None => systemd_creds("decrypt", RPC_KEY, bytes),
        })?;
        Ok(Some(Redacted::new(secret)))
    }

    fn store(&self, key: CredentialKey<'_>, secret: &Redacted<Vec<u8>>) -> io::Result<()> {
        let wrapping_key = self.wrapping_key()?;
        keys::write_record(
            key,
            || {
                let record = secret.with(|secret| {
                    if key.is_host() {
                        systemd_creds("encrypt", RPC_KEY, secret)
                    } else {
                        encode(wrapping_key, secret)
                    }
                })?;
                Ok(Redacted::new(record))
            },
            |_| Ok(()),
        )
    }

    fn delete(&self, key: CredentialKey<'_>) -> io::Result<()> {
        self.wrapping_key()?;
        keys::delete_record(key)
    }
}

fn encode(key: &[u8; 32], material: &[u8]) -> io::Result<Vec<u8>> {
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let cipher = XChaCha20Poly1305::new(key.into());
    let encrypted = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: material,
                aad: FORMAT,
            },
        )
        .map_err(|_| io::Error::other("could not encrypt Linux profile record"))?;
    Ok([FORMAT, &nonce, &encrypted].concat())
}

fn decode(key: &[u8; 32], record: &[u8]) -> io::Result<Vec<u8>> {
    let (nonce, ciphertext) = record
        .strip_prefix(FORMAT)
        .and_then(|record| record.split_at_checked(24))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid encrypted Linux profile record",
            )
        })?;
    let cipher = XChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: FORMAT,
            },
        )
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Linux profile unlock key was rejected",
            )
        })
}

/// The user manager decrypts this ciphertext into its credentials directory.
pub fn seal_service_key(key: &[u8; 32]) -> io::Result<Vec<u8>> {
    systemd_creds("encrypt", SYSTEMD_PROFILE_KEY, key)
}

fn systemd_creds(operation: &str, name: &str, material: &[u8]) -> io::Result<Vec<u8>> {
    if operation == "decrypt" {
        require_scoped_encryption(material)?;
    }
    let mut command = Command::new("/usr/bin/systemd-creds");
    command.args([operation, "--user"]);
    if operation == "encrypt" {
        command.arg("--with-key=host");
    } else {
        command.arg("--newline=no");
    }
    let mut child = command
        .arg(format!("--name={name}"))
        .args(["-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().expect("credential input is piped");
    let written = input.write_all(material);
    drop(input);
    let output = child.wait_with_output()?;
    let mut material = Zeroizing::new(output.stdout);
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "systemd-creds {operation} failed ({})",
            output.status
        )));
    }
    written?;
    if operation == "encrypt" {
        require_scoped_encryption(&material)?;
    }
    Ok(std::mem::take(&mut *material))
}

fn require_scoped_encryption(blob: &[u8]) -> io::Result<()> {
    // systemd uses these format IDs for authenticated user credentials backed
    // by a host key, optionally combined with TPM2. The user broker selects
    // the scheme, so validate its result before saving any payload.
    const SCOPED_FORMATS: [[u8; 16]; 3] = [
        [
            0x55, 0xb9, 0xed, 0x1d, 0x38, 0x59, 0x4d, 0x43, 0xa8, 0x31, 0x9d, 0x2e, 0xbb, 0x33,
            0x2a, 0xc6,
        ],
        [
            0xef, 0x4a, 0xc1, 0x36, 0x79, 0xa9, 0x48, 0x0e, 0xa7, 0xdb, 0x68, 0x89, 0x7f, 0x9f,
            0x16, 0x5d,
        ],
        [
            0xad, 0xbc, 0x4c, 0xa3, 0xef, 0xb6, 0x42, 0x01, 0xba, 0x88, 0x1b, 0x6f, 0x2e, 0x40,
            0x95, 0xea,
        ],
    ];
    let mut header = [0u8; 18];
    if let Some(prefix) = blob.get(..24)
        && STANDARD.decode_slice(prefix, &mut header).is_ok()
        && SCOPED_FORMATS.contains(header.first_chunk::<16>().expect("fixed header width"))
    {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "systemd credential lacks authenticated user-scope encryption",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_require_the_key_and_authenticate_ciphertext() {
        let secret = [42; 64];
        let mut record = encode(&[11; 32], &secret).unwrap();
        assert!(!record.windows(secret.len()).any(|window| window == secret));
        assert_eq!(decode(&[11; 32], &record).unwrap(), secret);
        assert!(decode(&[12; 32], &record).is_err());
        *record.last_mut().unwrap() ^= 1;
        assert!(decode(&[11; 32], &record).is_err());
        assert!(decode(&[11; 32], &secret).is_err());
    }

    #[tokio::test]
    async fn independent_linux_custody_preserves_encrypted_profiles_across_reopen() {
        use crate::LocalProfile;
        use std::sync::Arc;

        let directory = tempfile::tempdir().unwrap();
        let key = |value| Zeroizing::new([value; 32]);
        let credentials = Arc::new(OsCredentialStore::unlocked(key(11)));
        let resident = LocalProfile::init(&directory.path().join("profile"), credentials)
            .await
            .unwrap();
        check_encrypted_profile(resident.directory()).unwrap();
        let reopened = LocalProfile::open(
            resident.directory(),
            Arc::new(OsCredentialStore::unlocked(key(11))),
        )
        .await
        .unwrap();
        assert_eq!(resident.host_id(), reopened.host_id());
        assert!(
            OsCredentialStore::unlocked(key(12))
                .verify_profile(resident.directory())
                .is_err()
        );

        let rpc_only = OsCredentialStore::rpc_only();
        let slot = CredentialKey::identity(resident.directory());
        assert_eq!(
            rpc_only.load(slot).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let host = CredentialKey::host(resident.directory());
        assert_eq!(
            rpc_only
                .store(host, &Redacted::new(vec![4; 32]))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied,
        );
        assert!(!host.path().exists());
    }

    #[test]
    fn systemd_null_key_output_is_rejected() {
        let null = [
            0x05, 0x84, 0x69, 0xda, 0xf6, 0xf5, 0x43, 0x24, 0x80, 0x05, 0x49, 0xda, 0x0f, 0x8e,
            0xa2, 0xfb, 0, 0,
        ];
        assert!(require_scoped_encryption(STANDARD.encode(null).as_bytes()).is_err());
        let host = [
            0x55, 0xb9, 0xed, 0x1d, 0x38, 0x59, 0x4d, 0x43, 0xa8, 0x31, 0x9d, 0x2e, 0xbb, 0x33,
            0x2a, 0xc6, 0, 0,
        ];
        assert!(require_scoped_encryption(STANDARD.encode(host).as_bytes()).is_ok());
        assert!(require_scoped_encryption(&[42; 32]).is_err());
    }
}
