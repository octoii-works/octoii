//! Local operator authorization for inbound execution peers.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read as _},
    path::PathBuf,
};

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use octoii_core::{AccessMode, HostId, WorkspaceId};
use octoii_e2ee::{
    DeviceId, DeviceRoster, Permission, RosterDevice, ScopeId, ScopeKeyMode, XWingPublicKey,
};
use rand::{RngCore as _, rngs::OsRng};
use serde::{Deserialize, Serialize};

use super::{LocalProfile, create_private_directory};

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

#[derive(Clone)]
pub struct ExecPeerGrants {
    directory: PathBuf,
    receiver: HostId,
    authority: VerifyingKey,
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

impl LocalProfile {
    /// Resident daemon identity for the peer transport and exact-operation signatures.
    pub fn exec_device_signer(&self) -> SigningKey {
        self.identity.clone()
    }

    pub fn exec_peer_grants(&self) -> ExecPeerGrants {
        ExecPeerGrants {
            directory: self.directory.join("exec-grants"),
            receiver: self.host_id(),
            authority: self.authority.verifying_key(),
        }
    }

    pub fn grant_exec_peer(
        &self,
        peer: HostId,
        agreement_key: XWingPublicKey,
        grant: ExecPeerGrant,
    ) -> io::Result<()> {
        if peer == self.host_id()
            || peer.verifying_key().map_or(true, |key| key.is_weak())
            || grant.generation == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid exec peer grant",
            ));
        }
        self.update_exec_grants(peer, Some(agreement_key), |grants| {
            grants.insert(grant.workspace, grant);
        })
    }

    pub fn revoke_exec_peer(&self, peer: HostId, workspace: Option<WorkspaceId>) -> io::Result<()> {
        self.update_exec_grants(peer, None, |grants| match workspace {
            Some(workspace) => {
                grants.remove(&workspace);
            }
            None => grants.clear(),
        })
    }

    fn update_exec_grants(
        &self,
        peer: HostId,
        agreement_key: Option<XWingPublicKey>,
        update: impl FnOnce(&mut BTreeMap<WorkspaceId, ExecPeerGrant>),
    ) -> io::Result<()> {
        let store = self.exec_peer_grants();
        create_private_directory(&store.directory)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(store.directory.join("lock"))?;
        lock.lock()?;
        let device = DeviceId::from_ed25519_bytes(peer.0);
        let previous = store.load(peer)?;
        let agreement_key = agreement_key.or_else(|| {
            previous
                .as_ref()?
                .roster
                .devices
                .get(&device)
                .map(|member| member.agreement_key.clone())
        });
        let mut workspaces =
            previous.map_or_else(BTreeMap::new, |verified| verified.record.workspaces);
        update(&mut workspaces);
        let path = store.path(peer);
        if workspaces.is_empty() {
            match fs::remove_file(path) {
                Ok(()) => return File::open(&store.directory)?.sync_all(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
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
        roster.sign(&self.authority).map_err(io::Error::other)?;
        let body = postcard::to_stdvec(&GrantRecord {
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

    pub fn load(&self, peer: HostId) -> io::Result<Option<VerifiedExecPeer>> {
        let file = match File::open(self.path(peer)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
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
        let (record, rest) =
            postcard::take_from_bytes::<GrantRecord>(body).map_err(io::Error::other)?;
        let roster = DeviceRoster::decode(&record.roster).map_err(io::Error::other)?;
        if !rest.is_empty()
            || record.receiver != self.receiver
            || record.peer != peer
            || record.workspaces.is_empty()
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
        Ok(Some(VerifiedExecPeer { record, roster }))
    }

    fn path(&self, peer: HostId) -> PathBuf {
        self.directory.join(peer.to_string())
    }
}

fn invalid_grant() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "invalid signed exec peer grant",
    )
}
