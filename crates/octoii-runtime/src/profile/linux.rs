//! Linux profile custody. The wrapping key enters the daemon through its bootstrap only.

use base64::{Engine, engine::general_purpose::STANDARD};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use rand::{RngCore, rngs::OsRng};
use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use zeroize::Zeroizing;

use super::{AUTHORITY_FILE, IDENTITY_FILE, ProfileRootStore, install_profile_root_store, keys};

pub const SYSTEMD_PROFILE_KEY: &str = "octoii-profile-key";
pub const UNLOCK_SOCKET: &str = "daemon-unlock.sock";
const RPC_KEY: &str = "octoii-local-rpc";
const FORMAT: &[u8] = b"octoii-linux-profile-v1:";
static ENABLED: AtomicBool = AtomicBool::new(false);
static UNLOCK_KEY: OnceLock<Zeroizing<[u8; 32]>> = OnceLock::new();

pub fn install() -> io::Result<()> {
    install_profile_root_store(LinuxStore)?;
    ENABLED.store(true, Ordering::Release);
    Ok(())
}

pub(super) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

pub fn unlock(key: Zeroizing<[u8; 32]>) -> io::Result<()> {
    UNLOCK_KEY.set(key).map_err(|_| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Linux profile is already unlocked",
        )
    })
}

pub fn verify_key(directory: &Path, key: &[u8; 32]) -> io::Result<()> {
    for name in [IDENTITY_FILE, AUTHORITY_FILE] {
        let record = fs::read(directory.join(name))?;
        let _ = Zeroizing::new(decode(key, &record)?);
    }
    Ok(())
}

pub fn check_encrypted_profile(directory: &Path) -> io::Result<()> {
    for name in [IDENTITY_FILE, AUTHORITY_FILE] {
        let record = fs::read(directory.join(name))?;
        if !record.starts_with(FORMAT) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Linux resident service requires an encrypted profile",
            ));
        }
    }
    Ok(())
}

fn key() -> io::Result<&'static [u8; 32]> {
    UNLOCK_KEY
        .get()
        .map(|key| &**key)
        .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "Linux profile is locked"))
}

struct LinuxStore;

impl ProfileRootStore for LinuxStore {
    fn put(&self, material: &[u8]) -> io::Result<Vec<u8>> {
        encode(key()?, material)
    }

    fn get(&self, record: &[u8]) -> io::Result<Vec<u8>> {
        decode(key()?, record)
    }

    fn remove(&self, _: &[u8]) -> io::Result<()> {
        Ok(())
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

pub(super) fn load_rpc_credential(directory: &Path, name: &str) -> io::Result<[u8; 32]> {
    let encrypted = fs::read(directory.join(name))?;
    let material = Zeroizing::new(systemd_creds("decrypt", RPC_KEY, &encrypted)?);
    material.as_slice().try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid local RPC credential length",
        )
    })
}

pub(super) fn persist_rpc_credential(
    directory: &Path,
    name: &str,
    key: &[u8; 32],
) -> io::Result<()> {
    if directory.join(name).try_exists()? {
        return Ok(());
    }
    let encrypted = systemd_creds("encrypt", RPC_KEY, key)?;
    keys::persist_sealed(directory, name, &encrypted)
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
    let material = Zeroizing::new(output.stdout);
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
    Ok(material.to_vec())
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
