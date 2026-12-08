//! Local operator authorization for inbound execution peers.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read as _},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use ed25519_dalek::{Signature, VerifyingKey};
use octoii_core::{AccessMode, HostId, WorkspaceId};
use octoii_e2ee::{
    DeviceId, DeviceRoster, Permission, RosterDevice, ScopeId, ScopeKeyMode, XWingPublicKey,
};
use octoii_storage::codec::{
    RecordFamily, VersionedRecord, decode_record, encode_record, families,
};
use rand::{RngCore as _, rngs::OsRng};
use serde::{Deserialize, Serialize};

use octoii_runtime::profile::ProfileAuthority;

use crate::LocalProfile;

mod cache;
use cache::{GrantCache, Stamp};

const GRANT_DOMAIN: &[u8] = b"octoii/v1/exec/grant\0";
const MAX_RECORD: usize = 64 * 1024;
const SIGNATURE_LEN: usize = 64;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecPeerGrant {
    pub workspace: WorkspaceId,
    pub generation: u64,
    pub ceiling: AccessMode,
}

#[derive(Deserialize, Serialize)]
struct GrantRecord {
    receiver: HostId,
    peer: HostId,
    revision: [u8; 16],
    workspaces: BTreeMap<WorkspaceId, ExecPeerGrant>,
    roster: Vec<u8>,
}

impl VersionedRecord for GrantRecord {
    const FAMILY: RecordFamily = families::EXEC_GRANT;
}

#[derive(Clone)]
pub struct ExecPeerGrants {
    directory: PathBuf,
    receiver: HostId,
    authority: VerifyingKey,
    cache: Arc<Mutex<GrantCache>>,
}

/// The resident holds these signing rights after its profile has opened.
pub struct ExecPeerAdministrator {
    store: ExecPeerGrants,
    authority: ProfileAuthority,
}

pub struct VerifiedExecPeer {
    record: GrantRecord,
    roster: DeviceRoster,
}

impl VerifiedExecPeer {
    pub fn revision(&self) -> [u8; 16] {
        self.record.revision
    }

    pub fn roster(&self) -> &DeviceRoster {
        &self.roster
    }

    pub fn grant(&self, workspace: WorkspaceId) -> Option<ExecPeerGrant> {
        self.record.workspaces.get(&workspace).copied()
    }
}

impl ExecPeerGrants {
    pub(crate) fn new(profile: &LocalProfile) -> Self {
        Self {
            directory: profile.directory().join("exec-grants"),
            receiver: profile.host_id(),
            authority: profile.signing_authority().verifying_key(),
            cache: Arc::default(),
        }
    }
}

impl ExecPeerAdministrator {
    pub(crate) fn new(profile: &LocalProfile) -> Self {
        Self {
            store: ExecPeerGrants::new(profile),
            authority: profile.signing_authority(),
        }
    }

    pub fn grants(&self) -> &ExecPeerGrants {
        &self.store
    }

    pub fn enroll(
        &self,
        peer: HostId,
        key: XWingPublicKey,
        grants: Vec<ExecPeerGrant>,
    ) -> io::Result<()> {
        self.update(peer, Some(key), |revision, workspaces| {
            if revision.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "peer is already enrolled",
                ));
            }
            for grant in grants {
                if workspaces.insert(grant.workspace, grant).is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "duplicate workspace grant",
                    ));
                }
            }
            Ok(true)
        })
    }

    pub fn grant(
        &self,
        peer: HostId,
        grant: ExecPeerGrant,
        expected_revision: [u8; 16],
    ) -> io::Result<()> {
        self.update(peer, None, |revision, workspaces| {
            if revision != Some(expected_revision) {
                return Err(invalid_grant());
            }
            workspaces.insert(grant.workspace, grant);
            Ok(true)
        })
    }

    pub fn revoke(&self, peer: HostId, expected_revision: Option<[u8; 16]>) -> io::Result<()> {
        self.update(peer, None, |revision, _| {
            if revision != expected_revision {
                return Err(invalid_grant());
            }
            Ok(false)
        })
    }

    fn update(
        &self,
        peer: HostId,
        agreement_key: Option<XWingPublicKey>,
        update: impl FnOnce(
            Option<[u8; 16]>,
            &mut BTreeMap<WorkspaceId, ExecPeerGrant>,
        ) -> io::Result<bool>,
    ) -> io::Result<()> {
        let store = &self.store;
        if peer == store.receiver || peer.verifying_key().map_or(true, |key| key.is_weak()) {
            return Err(invalid_grant());
        }
        create_directory(&store.directory)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(store.directory.join("lock"))?;
        lock.lock()?;
        let device = DeviceId::from_ed25519_bytes(peer.0);
        let previous = store.load(peer)?;
        let enrolled_key = (|| {
            previous
                .as_ref()?
                .roster
                .devices
                .get(&device)
                .map(|member| member.agreement_key.clone())
        })();
        if enrolled_key
            .as_ref()
            .is_some_and(|old| agreement_key.as_ref().is_some_and(|new| old != new))
        {
            return Err(invalid_grant());
        }
        let agreement_key = agreement_key.or(enrolled_key);
        let revision = previous.as_ref().map(|verified| verified.revision());
        let mut workspaces =
            previous.map_or_else(BTreeMap::new, |verified| verified.record.workspaces.clone());
        let keep = update(revision, &mut workspaces)?;
        let path = store.path(peer);
        if !keep {
            match fs::remove_file(path) {
                Ok(()) => {
                    return File::open(&store.directory)?.sync_all();
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        if workspaces.values().any(|grant| grant.generation == 0) {
            return Err(invalid_grant());
        }

        let mut revision = [0; 16];
        OsRng.fill_bytes(&mut revision);
        // The enrolled public key is bound to the peer in the admission roster.
        // This roster authorizes tunnel admission only.
        let mut roster = DeviceRoster::new(ScopeId(revision), 0, 0, ScopeKeyMode::Enveloped);
        roster.devices.insert(
            device,
            RosterDevice {
                agreement_key: agreement_key.ok_or_else(invalid_grant)?,
                permissions: [Permission::Read].into(),
            },
        );
        self.authority.sign_roster(&mut roster)?;
        let body = encode_record(&GrantRecord {
            receiver: store.receiver,
            peer,
            revision,
            workspaces,
            roster: roster.encode().map_err(io::Error::other)?,
        })
        .map_err(io::Error::other)?;
        if body.len() + SIGNATURE_LEN > MAX_RECORD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many exec grants for peer",
            ));
        }
        let signature = self.authority.sign(&[GRANT_DOMAIN, &body].concat());
        let mut file = tempfile::NamedTempFile::new_in(&store.directory)?;
        use std::io::Write as _;
        file.write_all(&body)?;
        file.write_all(&signature.to_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        File::open(&store.directory)?.sync_all()
    }
}

impl ExecPeerGrants {
    pub fn authority(&self) -> &VerifyingKey {
        &self.authority
    }

    /// Refresh from the signed file only when the underlying grant changes.
    pub fn load(&self, peer: HostId) -> io::Result<Option<Arc<VerifiedExecPeer>>> {
        let path = self.path(peer);
        let stamp = match Self::stamp(&path) {
            Ok(stamp) => stamp,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.cache()?.remove(peer);
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if let Some(hit) = self.cache()?.get(peer, stamp) {
            return Ok(Some(hit));
        }

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&path)?;
        if Stamp::new(&file.metadata()?) != stamp {
            return Err(invalid_grant());
        }
        let grant = Arc::new(self.verify(peer, &file)?);
        if Self::stamp(&path)? != stamp {
            return Err(invalid_grant());
        }
        self.cache()?.insert(peer, stamp, grant.clone());
        Ok(Some(grant))
    }

    fn cache(&self) -> io::Result<MutexGuard<'_, GrantCache>> {
        self.cache
            .lock()
            .map_err(|_| io::Error::other("peer grant cache unavailable"))
    }

    fn stamp(path: &Path) -> io::Result<Stamp> {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_RECORD as u64 {
            return Err(invalid_grant());
        }
        Ok(Stamp::new(&metadata))
    }

    fn verify(&self, peer: HostId, file: &File) -> io::Result<VerifiedExecPeer> {
        let mut wire = Vec::new();
        file.take(MAX_RECORD as u64 + 1).read_to_end(&mut wire)?;
        let (body, signature) = wire
            .split_last_chunk::<SIGNATURE_LEN>()
            .ok_or_else(invalid_grant)?;
        if wire.len() > MAX_RECORD {
            return Err(invalid_grant());
        }
        self.authority
            .verify_strict(
                &[GRANT_DOMAIN, body].concat(),
                &Signature::from_bytes(signature),
            )
            .map_err(|_| invalid_grant())?;
        let record = decode_record::<GrantRecord>(body).map_err(io::Error::other)?;
        let roster = DeviceRoster::decode(&record.roster).map_err(io::Error::other)?;
        if record.receiver != self.receiver
            || record.peer != peer
            || roster.scope_id != ScopeId(record.revision)
            || roster.devices.len() != 1
            || !roster
                .devices
                .contains_key(&DeviceId::from_ed25519_bytes(peer.0))
            || record
                .workspaces
                .iter()
                .any(|(id, grant)| *id != grant.workspace || grant.generation == 0)
        {
            return Err(invalid_grant());
        }
        roster
            .verify_signature(&self.authority)
            .map_err(io::Error::other)?;
        Ok(VerifiedExecPeer { record, roster })
    }

    fn path(&self, peer: HostId) -> PathBuf {
        self.directory.join(peer.to_string())
    }
}

fn create_directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)?;
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "profile path is not a real directory",
        ));
    }
    if metadata.permissions().mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "profile directory may only be writable by its owner",
        ));
    }
    Ok(())
}

fn invalid_grant() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "invalid signed exec peer grant",
    )
}

#[cfg(test)]
pub(crate) fn grant_exec_peer(
    profile: &LocalProfile,
    peer: HostId,
    agreement_key: XWingPublicKey,
    grant: ExecPeerGrant,
) -> io::Result<()> {
    ExecPeerAdministrator::new(profile).update(peer, Some(agreement_key), |_, grants| {
        grants.insert(grant.workspace, grant);
        Ok(true)
    })
}

#[cfg(test)]
pub(crate) fn revoke_exec_peer(
    profile: &LocalProfile,
    peer: HostId,
    workspace: Option<WorkspaceId>,
) -> io::Result<()> {
    ExecPeerAdministrator::new(profile).update(peer, None, |revision, grants| {
        if let Some(workspace) = workspace
            && revision.is_some()
        {
            grants.remove(&workspace);
            return Ok(true);
        }
        Ok(false)
    })
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use octoii_e2ee::XWingSecretKey;

    use super::*;

    #[tokio::test]
    async fn cached_grants_reuse_verified_bytes_and_observe_external_revocation() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let writer = ExecPeerAdministrator::new(&profile);
        let reader = ExecPeerGrants::new(&profile);
        let clone = reader.clone();
        let peer = HostId::from_verifying_key(&SigningKey::from_bytes(&[4; 32]).verifying_key());
        let key = XWingSecretKey::from_seed(&[8; 32]).unwrap().public_key();
        writer.enroll(peer, key, vec![]).unwrap();

        let enrolled = reader.load(peer).unwrap().unwrap();
        assert!(Arc::ptr_eq(&enrolled, &clone.load(peer).unwrap().unwrap()));
        let grant = ExecPeerGrant {
            workspace: WorkspaceId([7; 16]),
            generation: 3,
            ceiling: AccessMode::Ask,
        };
        writer.grant(peer, grant, enrolled.revision()).unwrap();
        let updated = reader.load(peer).unwrap().unwrap();
        assert_ne!(enrolled.revision(), updated.revision());
        assert_eq!(updated.grant(grant.workspace), Some(grant));
        writer.revoke(peer, Some(updated.revision())).unwrap();
        assert!(reader.load(peer).unwrap().is_none());
        assert!(clone.load(peer).unwrap().is_none());
    }

    #[tokio::test]
    async fn changing_cached_grant_bytes_fails_closed() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let writer = ExecPeerAdministrator::new(&profile);
        let peer = HostId::from_verifying_key(&SigningKey::from_bytes(&[4; 32]).verifying_key());
        let key = XWingSecretKey::from_seed(&[8; 32]).unwrap().public_key();
        writer.enroll(peer, key, vec![]).unwrap();
        let reader = writer.grants();
        assert!(reader.load(peer).unwrap().is_some());

        let path = reader.path(peer);
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, bytes).unwrap();
        File::open(path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5)),
            )
            .unwrap();
        assert!(reader.load(peer).is_err());
    }

    #[tokio::test]
    async fn enrollment_and_revision_fences_are_independent_of_workspace_grants() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let peer = HostId::from_verifying_key(&SigningKey::from_bytes(&[4; 32]).verifying_key());
        let key = XWingSecretKey::from_seed(&[8; 32]).unwrap().public_key();
        let administrator = ExecPeerAdministrator::new(&profile);
        let workspace = WorkspaceId([7; 16]);
        administrator.enroll(peer, key, vec![]).unwrap();
        let enrolled = administrator.grants().load(peer).unwrap().unwrap();
        assert!(enrolled.grant(workspace).is_none());
        let revision = enrolled.revision();
        let grant = ExecPeerGrant {
            workspace,
            generation: 3,
            ceiling: AccessMode::Ask,
        };
        administrator.grant(peer, grant, revision).unwrap();
        let granted = administrator.grants().load(peer).unwrap().unwrap();
        assert_ne!(granted.revision(), revision);
        assert_eq!(granted.grant(workspace), Some(grant));
        assert!(administrator.revoke(peer, Some(revision)).is_err());
        administrator
            .revoke(peer, Some(granted.revision()))
            .unwrap();
        assert!(administrator.grants().load(peer).unwrap().is_none());
    }
}
