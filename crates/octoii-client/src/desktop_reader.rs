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

use octoii_core::proc_kernel::{SessionId, is_mobile_approval};
use octoii_storage::{
    CATALOG_SESSION_INDEX, HostId, OctoiiStore, ReadOnlyEnvelope, ReadView, StoreError, Volume,
    VolumeReader,
    native::{Engine, NativeSiphon, NativeVolumeStore, VolumeReadAccess, load_pack_library},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    projection::{PendingState, decode, read_session},
    ui_os::WorkbenchSnapshot,
};

pub const PROFILE_DIR: &str = "proc.v1";
pub const PACK_DIR: &str = "pack";
pub const READER_DIR: &str = "desktop-reader.v1";
pub const RECIPIENT_FILE: &str = "recipient";
const MAX_GRANT_BYTES: u64 = 2 * 1024 * 1024;
const TRANSCRIPT_TAIL: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopVolume {
    Catalog,
    Memory,
    Session(SessionId),
}

impl DesktopVolume {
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
            Self::Session(id) => format!("session-{}", hex::encode(id.0)),
        }
    }
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub struct DesktopReadGrant {
    pub authority: [u8; 32],
    pub volume: [u8; 16],
    pub trusted_roster: [u8; 32],
    pub rosters: Vec<Vec<u8>>,
    pub envelopes: Vec<Vec<u8>>,
}

pub type DesktopStore = OctoiiStore<NativeVolumeStore, ReadOnlyEnvelope>;

pub struct DesktopReader {
    engine: Rc<Engine>,
    grants: PathBuf,
    authority: HostId,
    recipient: Zeroizing<[u8; 32]>,
    stores: RefCell<BTreeMap<String, (DesktopReadGrant, Rc<DesktopStore>)>>,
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

impl DesktopReader {
    pub fn open_locked(profile: &Path, daemon: &Path) -> Result<Self, Error> {
        let library = load_pack_library(daemon).map_err(io::Error::other)?;
        Self::open(profile, library)
    }

    pub fn open(profile: &Path, library: NativeSiphon) -> Result<Self, Error> {
        let private = profile.join(PROFILE_DIR);
        let grants = private.join(READER_DIR);
        let mut file = File::open(grants.join(RECIPIENT_FILE))?;
        let mut authority = [0; 32];
        file.read_exact(&mut authority)?;
        let mut recipient = Zeroizing::new([0u8; 32]);
        file.read_exact(recipient.as_mut())?;
        if file.read(&mut [0u8; 1])? != 0 {
            return Err(Error::Grant);
        }
        Ok(Self {
            engine: Rc::new(
                library
                    .open_read_only(&private.join(PACK_DIR))
                    .map_err(io::Error::other)?,
            ),
            grants,
            authority: HostId(authority),
            recipient,
            stores: RefCell::default(),
        })
    }

    pub fn open_volume(&self, target: DesktopVolume) -> Result<Rc<DesktopStore>, Error> {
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

    fn grant(&self, key: &str) -> Result<DesktopReadGrant, Error> {
        let file = File::open(self.grants.join(key))?;
        let mut bytes = Vec::new();
        file.take(MAX_GRANT_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_GRANT_BYTES {
            return Err(Error::Grant);
        }
        let (grant, rest): (DesktopReadGrant, _) =
            postcard::take_from_bytes(&bytes).map_err(|_| Error::Grant)?;
        if !rest.is_empty() || grant.authority != self.authority.0 {
            return Err(Error::Grant);
        }
        Ok(grant)
    }

    fn open_grant(
        &self,
        target: DesktopVolume,
        grant: &DesktopReadGrant,
    ) -> Result<DesktopStore, Error> {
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
                    recipient_secret: &self.recipient,
                    rosters: &grant.rosters,
                    envelopes: &grant.envelopes,
                    strict: false,
                },
            )],
        )?)
    }

    pub async fn workbench(&self, now_ms: u64) -> Result<WorkbenchSnapshot, Error> {
        self.workbench_with_transcripts(now_ms, &Default::default())
            .await
    }

    pub async fn workbench_with_transcripts(
        &self,
        now_ms: u64,
        transcript_sessions: &std::collections::BTreeSet<SessionId>,
    ) -> Result<WorkbenchSnapshot, Error> {
        let catalog = self.open_volume(DesktopVolume::Catalog)?;
        let view = catalog
            .open_view(catalog.volume_id(Volume::Catalog))
            .await?;
        let Some(sessions) = view.get(CATALOG_SESSION_INDEX).await? else {
            return Ok(WorkbenchSnapshot::default());
        };
        let sessions: Vec<SessionId> = decode(&sessions)?;
        let mut snapshot = WorkbenchSnapshot::default();
        for id in sessions {
            let target = DesktopVolume::Session(id);
            let store = match self.open_volume(target) {
                Ok(store) => store,
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let projection = if transcript_sessions.contains(&id) {
                snapshot.transcript_sessions.insert(id);
                match read_session(&store, id, TRANSCRIPT_TAIL, now_ms).await {
                    Ok(projection) => projection,
                    // A failed transcript read should still leave verified navigation and Inbox data.
                    Err(_) => read_session(&store, id, 0, now_ms).await?,
                }
            } else {
                read_session(&store, id, 0, now_ms).await?
            };
            snapshot.sessions.push(projection.session);
            snapshot.processes.extend(projection.procs);
            snapshot.transcripts.extend(
                projection
                    .transcripts
                    .into_iter()
                    .map(|tail| (tail.instance, Arc::new(tail))),
            );
            snapshot.pending.insert(
                id,
                projection
                    .pending
                    .into_iter()
                    .filter(|intent| is_mobile_approval(&intent.intent.payload))
                    .map(|intent| intent.state)
                    .chain(
                        projection
                            .approval_receipts
                            .into_iter()
                            .filter(|receipt| is_mobile_approval(&receipt.signed))
                            .map(|receipt| PendingState::from(receipt.status)),
                    )
                    .collect(),
            );
        }
        Ok(snapshot)
    }
}
