//! Authority-issued pack access for the local desktop reader.
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use octoii_core::SessionId;
use octoii_protocol::window::WindowSnapshot;
use octoii_storage::{
    HostId, OctoiiStore, ReadOnlyEnvelope, ReadView, StoreError, Volume, VolumeReader,
    codec::{VersionedRecord, decode_record, tags},
    keys::CATALOG_SESSION_INDEX,
    native::{Engine, NativeSiphon, NativeVolumeStore, VolumeReadAccess, load_pack_library},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{projection::read_session, wire_storage::volume_cursor};

pub const PROFILE_DIR: &str = "proc.v1";
pub const PACK_DIR: &str = "pack";
pub const READER_DIR: &str = "desktop-reader.v1";
pub const RECIPIENT_FILE: &str = "recipient";
const MAX_GRANT_BYTES: u64 = 3 * 1024 * 1024;
const ENTRY_TAIL: usize = 128;
const RECIPIENT_HEADER: [u8; 2] = [2, 1];

/// The scoped reader's private recipient record. The version identifies the
/// key material format independently of the native library's C ABI.
pub struct ScopedRecipient {
    pub authority: [u8; 32],
    pub seed: Zeroizing<[u8; 32]>,
}

impl ScopedRecipient {
    pub const ENCODED_LEN: usize = 2 + 32 + 32;

    pub fn encode(&self) -> Zeroizing<[u8; Self::ENCODED_LEN]> {
        let mut record = Zeroizing::new([0; Self::ENCODED_LEN]);
        record[..2].copy_from_slice(&RECIPIENT_HEADER);
        record[2..34].copy_from_slice(&self.authority);
        record[34..].copy_from_slice(self.seed.as_ref());
        record
    }

    pub fn decode(record: &[u8]) -> Result<Self, Error> {
        let record = record.strip_prefix(&RECIPIENT_HEADER).ok_or(Error::Grant)?;
        let ([authority, seed], []) = record.as_chunks::<32>() else {
            return Err(Error::Grant);
        };
        Ok(Self {
            authority: *authority,
            seed: Zeroizing::new(*seed),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopedVolume {
    Catalog,
    Memory,
    Session(SessionId),
}

impl ScopedVolume {
    pub fn volume(self) -> Volume {
        match self {
            Self::Catalog => Volume::Catalog,
            Self::Memory => Volume::Memory,
            Self::Session(id) => Volume::Session(id.0),
        }
    }

    pub fn record(self) -> String {
        match self {
            Self::Catalog => "catalog".into(),
            Self::Memory => "memory".into(),
            Self::Session(id) => format!("session-{id}"),
        }
    }
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub struct ReadGrant {
    pub authority: [u8; 32],
    pub volume: [u8; 16],
    pub trusted_roster: [u8; 32],
    pub rosters: Vec<Vec<u8>>,
    pub envelopes: Vec<Vec<u8>>,
}

impl VersionedRecord for ReadGrant {
    const SCHEMA_TAG: u16 = tags::READ_GRANT;
}

pub type ScopedStore = OctoiiStore<NativeVolumeStore, ReadOnlyEnvelope>;

pub struct ScopedReader {
    engine: Rc<Engine>,
    grants: PathBuf,
    authority: HostId,
    recipient: Zeroizing<[u8; 32]>,
    stores: RefCell<BTreeMap<String, (ReadGrant, Rc<ScopedStore>)>>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("invalid desktop read grant")]
    Grant,
}

impl ScopedReader {
    pub fn open_locked(profile: &Path, daemon: &Path) -> Result<Self, Error> {
        let library = load_pack_library(daemon).map_err(io::Error::other)?;
        Self::open(profile, library)
    }

    pub fn open(profile: &Path, library: NativeSiphon) -> Result<Self, Error> {
        let private = profile.join(PROFILE_DIR);
        let grants = private.join(READER_DIR);
        let mut file = File::open(grants.join(RECIPIENT_FILE))?;
        let mut record = Zeroizing::new([0; ScopedRecipient::ENCODED_LEN]);
        file.read_exact(record.as_mut())?;
        if file.read(&mut [0u8; 1])? != 0 {
            return Err(Error::Grant);
        }
        let ScopedRecipient { authority, seed } = ScopedRecipient::decode(record.as_ref())?;
        Ok(Self {
            engine: Rc::new(
                library
                    .open_read_only(&private.join(PACK_DIR))
                    .map_err(io::Error::other)?,
            ),
            grants,
            authority: HostId(authority),
            recipient: seed,
            stores: RefCell::default(),
        })
    }

    pub fn open_volume(&self, target: ScopedVolume) -> Result<Rc<ScopedStore>, Error> {
        let record = target.record();
        let mut stores = self.stores.borrow_mut();
        let grant = match self.grant(&record) {
            Ok(grant) => grant,
            Err(error) => {
                stores.remove(&record);
                return Err(error);
            }
        };
        if let Some((previous, store)) = stores.get(&record)
            && *previous == grant
        {
            return Ok(store.clone());
        }
        stores.remove(&record);
        let store = Rc::new(self.open_grant(target, &grant)?);
        stores.insert(record, (grant, store.clone()));
        Ok(store)
    }

    fn grant(&self, key: &str) -> Result<ReadGrant, Error> {
        let file = File::open(self.grants.join(key))?;
        let mut bytes = Vec::new();
        file.take(MAX_GRANT_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_GRANT_BYTES {
            return Err(Error::Grant);
        }
        let grant = decode_record::<ReadGrant>(&bytes)?;
        if grant.authority != self.authority.0 {
            return Err(Error::Grant);
        }
        Ok(grant)
    }

    fn open_grant(&self, target: ScopedVolume, grant: &ReadGrant) -> Result<ScopedStore, Error> {
        let volume = target.volume();
        let authority = HostId(grant.authority);
        Ok(OctoiiStore::enroll_observer(
            self.engine.clone(),
            authority,
            vec![(
                volume,
                VolumeReadAccess {
                    volume: octoii_storage::VolumeId(grant.volume),
                    authority: grant.authority,
                    trusted_roster: grant.trusted_roster,
                    device: VolumeReadAccess::DELEGATED_READER,
                    recipient_seed: &self.recipient,
                    rosters: &grant.rosters,
                    envelopes: &grant.envelopes,
                    strict: false,
                },
            )],
        )?)
    }

    pub async fn window_overview(&self, now_ms: u64) -> Result<WindowSnapshot, Error> {
        self.window_snapshot(now_ms, &Default::default()).await
    }

    pub async fn window_snapshot(
        &self,
        now_ms: u64,
        agent_sessions: &std::collections::BTreeSet<SessionId>,
    ) -> Result<WindowSnapshot, Error> {
        let catalog = self.open_volume(ScopedVolume::Catalog)?;
        let view = catalog
            .open_view(catalog.volume_id(Volume::Catalog))
            .await?;
        let Some(sessions) = view.get(CATALOG_SESSION_INDEX).await? else {
            return Ok(WindowSnapshot::default());
        };
        let sessions = crate::records::CATALOG_SESSION_INDEX.decode(&sessions)?;
        let mut snapshot = WindowSnapshot::default();
        for id in sessions {
            let target = ScopedVolume::Session(id);
            let store = match self.open_volume(target) {
                Ok(store) => store,
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let projection = if agent_sessions.contains(&id) {
                snapshot.agent_sessions.insert(id);
                match read_session(&store, id, ENTRY_TAIL, now_ms).await {
                    Ok(projection) => projection,
                    // A failed entry read should still leave verified navigation and Inbox data.
                    Err(_) => read_session(&store, id, 0, now_ms).await?,
                }
            } else {
                read_session(&store, id, 0, now_ms).await?
            };
            snapshot.pending.insert(
                id,
                projection
                    .approval_activity()
                    .map(|approval| approval.state)
                    .collect(),
            );
            snapshot
                .session_cursors
                .insert(id, volume_cursor(&projection.cursor));
            snapshot.sessions.push(projection.session);
            snapshot.processes.extend(projection.procs);
            snapshot.proc_entries.extend(
                projection
                    .proc_entries
                    .into_iter()
                    .map(|tail| (tail.instance, Arc::new(tail))),
            );
        }
        Ok(snapshot)
    }
}
