//! Versioned Ring 0 persistence layer built on `octoii_storage::codec::RecordSchema`.
//!
//! Persists `Ring0Session` (including `FsScope` & `SessionLayout` metadata) and
//! `RevocationTable` snapshots atomically with `0600` permissions under `profile.storage_dir()`.
//! All records are wrapped in `octoii_storage`'s `O1` magic + `(tag, version)` envelopes so
//! schema evolution and Siphon volume migration share a single binary format.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use octoii_core::{ActorId, GrantId, RevocationTable, Ring0Session, SessionId};
use octoii_runtime::profile::{ensure_private_dir, write_private_file};
use octoii_storage::codec::{RecordSchema, families};
use serde::{Deserialize, Serialize};

const SESSION_SCHEMA: RecordSchema<Ring0Session> = RecordSchema::for_family(families::SESSION);
const REVOCATION_SCHEMA: RecordSchema<RevocationSnapshot> =
    RecordSchema::for_family(families::ROSTER_REVOCATION);

const SESSIONS_DIR: &str = "sessions";
const REVOCATIONS_FILE: &str = "revocations.o1";

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct RevocationSnapshot {
    revoked_grants: Vec<GrantId>,
    revoked_actors: Vec<ActorId>,
}

/// Durable versioned store for Ring 0 sessions and revocation lists.
#[derive(Clone)]
pub struct KernelPersistence {
    root: PathBuf,
}

impl KernelPersistence {
    pub fn open(storage_dir: impl AsRef<Path>) -> io::Result<Self> {
        let root = storage_dir.as_ref().to_path_buf();
        ensure_private_dir(&root)?;
        ensure_private_dir(&root.join(SESSIONS_DIR))?;
        Ok(Self { root })
    }

    pub fn load_sessions(&self) -> io::Result<BTreeMap<SessionId, Ring0Session>> {
        let dir = self.root.join(SESSIONS_DIR);
        let mut sessions = BTreeMap::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("o1") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let session = SESSION_SCHEMA
                .decode(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            sessions.insert(session.id, session);
        }
        Ok(sessions)
    }

    pub fn save_session(&self, session: &Ring0Session) -> io::Result<()> {
        let encoded = SESSION_SCHEMA
            .encode(session)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let target = self
            .root
            .join(SESSIONS_DIR)
            .join(format!("{}.o1", session.id));
        atomic_write_private(&target, &encoded)
    }

    pub fn load_revocations(&self) -> io::Result<RevocationTable> {
        let path = self.root.join(REVOCATIONS_FILE);
        if !path.exists() {
            return Ok(RevocationTable::default());
        }
        let bytes = fs::read(&path)?;
        let snap = REVOCATION_SCHEMA
            .decode(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let mut table = RevocationTable::default();
        for g in snap.revoked_grants {
            table.revoke_grant(g);
        }
        for a in snap.revoked_actors {
            table.revoke_actor(a);
        }
        Ok(table)
    }

    pub fn save_revocations(
        &self,
        revoked_grants: &[GrantId],
        revoked_actors: &[ActorId],
    ) -> io::Result<()> {
        let snap = RevocationSnapshot {
            revoked_grants: revoked_grants.to_vec(),
            revoked_actors: revoked_actors.to_vec(),
        };
        let encoded = REVOCATION_SCHEMA
            .encode(&snap)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        atomic_write_private(&self.root.join(REVOCATIONS_FILE), &encoded)
    }
}

fn atomic_write_private(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = target.with_extension(format!("tmp.{}", rand::random::<u64>()));
    write_private_file(&tmp, bytes)?;
    fs::rename(&tmp, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{FsScope, HostId, MountMode, VerifiedMount};
    use octoii_layout::SessionLayout;

    #[test]
    fn persistence_roundtrips_sessions_layout_and_revocations_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = KernelPersistence::open(dir.path()).unwrap();

        let sid = SessionId([0x11; 16]);
        let host = HostId([0x22; 32]);
        let mount =
            VerifiedMount::new(PathBuf::from("/workspace/app"), 1, 2, MountMode::ReadWrite)
                .unwrap();
        let scope = FsScope::new(PathBuf::from("/workspace/app"), vec![mount]).unwrap();
        let mut session = Ring0Session::open(sid, host, scope, 1000);
        let mut layout = SessionLayout::new(sid);
        layout.open_tab("shell", octoii_core::ProcId([0x33; 16]));
        session
            .update_metadata(1, layout.to_metadata_bytes().unwrap(), 2000)
            .unwrap();
        store.save_session(&session).unwrap();

        let g1 = GrantId([0xaa; 16]);
        let a1 = ActorId([0xbb; 32]);
        store.save_revocations(&[g1], &[a1]).unwrap();

        // Reopen from disk and verify exact state recovery.
        let reopened = KernelPersistence::open(dir.path()).unwrap();
        let loaded_sessions = reopened.load_sessions().unwrap();
        assert_eq!(loaded_sessions.get(&sid), Some(&session));
        let decoded_layout =
            SessionLayout::from_metadata_bytes(&loaded_sessions[&sid].metadata).unwrap();
        assert_eq!(decoded_layout, layout);

        let rev = reopened.load_revocations().unwrap();
        assert!(rev.is_grant_revoked(g1));
        assert!(rev.is_actor_revoked(a1));
    }
}
