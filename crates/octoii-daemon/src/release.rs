//! Release authentication shared by provisioning and binary replacement.

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

use ed25519_dalek::{Signature, VerifyingKey};
use octoii_protocol::release::{BUILD_VERSION, CLI_EXECUTABLE, DAEMON_EXECUTABLE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const DOMAIN: &str = "octoii/signed-release/v1";
const PUBLISHER_KEY: &str = include_str!("../release-ed25519.pub");
const MANIFEST_LIMIT: u64 = 4096;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum Artifact {
    Cli,
    Daemon,
}

impl Artifact {
    fn basename(self) -> &'static str {
        match self {
            Self::Cli => CLI_EXECUTABLE,
            Self::Daemon => DAEMON_EXECUTABLE,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub version: [u32; 3],
    pub target: String,
    pub size: u64,
    pub sha256: [u8; 32],
    pub signature: [[u8; 32]; 2],
}

pub struct VerifiedRelease<'a> {
    manifest: &'a ReleaseManifest,
}

impl ReleaseManifest {
    pub fn read(reader: impl Read) -> io::Result<Self> {
        let mut bytes = Vec::new();
        reader.take(MANIFEST_LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MANIFEST_LIMIT {
            return Err(invalid("release manifest exceeds its byte limit"));
        }
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    pub fn verify(
        &self,
        target: &str,
        current_version: Option<[u32; 3]>,
    ) -> io::Result<VerifiedRelease<'_>> {
        self.verify_artifact(Artifact::Daemon, target, current_version)
    }

    pub(crate) fn verify_artifact(
        &self,
        artifact: Artifact,
        target: &str,
        current_version: Option<[u32; 3]>,
    ) -> io::Result<VerifiedRelease<'_>> {
        let configured = PUBLISHER_KEY.trim();
        let mut key = [0; 32];
        hex::decode_to_slice(configured, &mut key).map_err(io::Error::other)?;
        let key = VerifyingKey::from_bytes(&key).map_err(io::Error::other)?;
        self.verify_with(&key, artifact, target, current_version)
    }

    pub(crate) fn verify_with(
        &self,
        key: &VerifyingKey,
        artifact: Artifact,
        target: &str,
        current_version: Option<[u32; 3]>,
    ) -> io::Result<VerifiedRelease<'_>> {
        if self.target != target
            || !matches!(
                self.target.as_str(),
                "aarch64-macos" | "x86_64-macos" | "aarch64-linux" | "x86_64-linux"
            )
            || self.size == 0
            || self.size > MAX_BINARY_BYTES
            || current_version.is_some_and(|current| self.version <= current)
        {
            return Err(invalid("incompatible release target, version, or size"));
        }
        let signature =
            Signature::from_slice(self.signature.as_flattened()).map_err(io::Error::other)?;
        key.verify_strict(&self.signed_bytes(artifact)?, &signature)
            .map_err(|_| {
                io::Error::new(io::ErrorKind::PermissionDenied, "invalid release signature")
            })?;
        Ok(VerifiedRelease { manifest: self })
    }

    pub(crate) fn signed_bytes(&self, artifact: Artifact) -> io::Result<Vec<u8>> {
        let [major, minor, patch] = self.version;
        Ok(format!(
            "{DOMAIN}\n{}\n{major}.{minor}.{patch}\n{}\n{}\n{}\n",
            artifact.basename(),
            self.target,
            self.size,
            hex::encode(self.sha256),
        )
        .into_bytes())
    }
}

impl VerifiedRelease<'_> {
    pub fn manifest(&self) -> &ReleaseManifest {
        self.manifest
    }

    /// Verify bytes in a private file and return only an immutable-size staged copy.
    /// The destination is replaced only after both independent checks succeed.
    #[cfg(test)]
    pub fn install(&self, binary: impl Read, destination: &Path) -> io::Result<()> {
        self.install_guarded(binary, destination, || Ok(()))
    }

    pub(crate) fn install_guarded(
        &self,
        binary: impl Read,
        destination: &Path,
        guard: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let parent = destination
            .parent()
            .ok_or_else(|| invalid("missing release destination directory"))?;
        if !destination.is_absolute() {
            return Err(invalid("release destination must be absolute"));
        }
        let expected = executable_identity(destination)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        self.copy_verified(binary, staged.as_file_mut())?;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
        staged.as_file().sync_all()?;
        if executable_identity(destination)? != expected {
            return Err(invalid("release destination changed during staging"));
        }
        guard()?;
        staged.persist(destination).map_err(|error| error.error)?;
        File::open(parent)?.sync_all()
    }

    /// Prepare a verified package for transfer to a host without public egress.
    pub fn stage_transfer(&self, binary: impl Read) -> io::Result<File> {
        let mut file = tempfile::tempfile()?;
        self.copy_verified(binary, &mut file)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    }

    fn copy_verified(&self, binary: impl Read, writer: &mut impl Write) -> io::Result<()> {
        let mut input = binary.take(self.manifest.size + 1);
        let mut hasher = Sha256::new();
        let mut buffer = [0; 32 * 1024];
        let mut copied = 0u64;
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            copied += read as u64;
            if copied > self.manifest.size {
                return Err(invalid("release binary exceeds signed size"));
            }
            hasher.update(&buffer[..read]);
            writer.write_all(&buffer[..read])?;
        }
        let digest: [u8; 32] = hasher.finalize().into();
        if copied != self.manifest.size || digest != self.manifest.sha256 {
            return Err(invalid(
                "release binary differs from signed SHA-256 or size",
            ));
        }
        Ok(())
    }
}

pub fn local_target() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

pub fn build_version() -> io::Result<[u32; 3]> {
    let parts: Vec<_> = BUILD_VERSION
        .split('.')
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| invalid("invalid Octoii release version"))?;
    parts
        .try_into()
        .map_err(|_| invalid("invalid Octoii release version"))
}

fn executable_identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.uid() == nix::unistd::geteuid().as_raw()
                && metadata.mode() & 0o022 == 0 =>
        {
            Ok(Some((metadata.dev(), metadata.ino())))
        }
        Ok(_) => Err(invalid("release destination is not an owned regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    const TARGET: &str = "x86_64-linux";
    const BINARY: &[u8] = b"an authenticated fixture";

    #[test]
    fn signatures_bind_the_exact_executable_role() {
        let (key, manifest) = signed_manifest();
        let public = key.verifying_key();
        assert_eq!(
            manifest.signed_bytes(Artifact::Daemon).unwrap(),
            b"octoii/signed-release/v1\noctoii-daemon\n2.0.0\nx86_64-linux\n24\nc11e5cca6e9f2fcf0ccf0e6421aceb107cef192154877d4b555897fb5ad7b643\n"
        );
        assert!(
            manifest
                .verify_with(&public, Artifact::Daemon, TARGET, None)
                .is_ok()
        );
        assert!(
            manifest
                .verify_with(&public, Artifact::Cli, TARGET, None)
                .is_err()
        );
    }

    fn signed_manifest() -> (SigningKey, ReleaseManifest) {
        let key = SigningKey::from_bytes(&[71; 32]);
        let mut manifest = ReleaseManifest {
            version: [2, 0, 0],
            target: TARGET.into(),
            size: BINARY.len() as u64,
            sha256: Sha256::digest(BINARY).into(),
            signature: [[0; 32]; 2],
        };
        let sig = key.sign(&manifest.signed_bytes(Artifact::Daemon).unwrap());
        manifest
            .signature
            .as_flattened_mut()
            .copy_from_slice(&sig.to_bytes());
        (key, manifest)
    }

    #[test]
    fn failed_verification_leaves_existing_binary_untouched() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("octoii");
        fs::write(&dest, b"existing executable").unwrap();
        let (key, manifest) = signed_manifest();
        let verified = manifest
            .verify_with(
                &key.verifying_key(),
                Artifact::Daemon,
                TARGET,
                Some([1, 9, 0]),
            )
            .unwrap();
        assert!(verified.install(&b"bad bytes"[..], &dest).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"existing executable");
        verified.install(BINARY, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), BINARY);
    }

    #[test]
    fn transfer_requires_the_signature_target_version_length_and_digest() {
        let (key, mut manifest) = signed_manifest();
        let public = key.verifying_key();
        assert!(
            manifest
                .verify_with(&public, Artifact::Daemon, "aarch64-linux", None)
                .is_err()
        );
        assert!(
            manifest
                .verify_with(&public, Artifact::Daemon, TARGET, Some([2, 0, 0]))
                .is_err()
        );
        let verified = manifest
            .verify_with(&public, Artifact::Daemon, TARGET, None)
            .unwrap();
        let mut transfer = verified.stage_transfer(BINARY).unwrap();
        let mut bytes = Vec::new();
        transfer.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, BINARY);
        assert!(
            verified
                .stage_transfer([BINARY, b"extra"].concat().as_slice())
                .is_err()
        );
        let mut changed = BINARY.to_vec();
        changed[0] ^= 1;
        assert!(verified.stage_transfer(changed.as_slice()).is_err());
        manifest.sha256[0] ^= 1;
        assert!(
            manifest
                .verify_with(&public, Artifact::Daemon, TARGET, None)
                .is_err()
        );
    }
}
