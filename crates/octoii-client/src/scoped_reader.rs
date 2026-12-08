//! Authority-issued pack access for the local scoped reader.
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    rc::Rc,
};

use octoii_storage::{
    HostId, OctoiiStore, ReadOnlyEnvelope, ReadView, StoreError, Volume, VolumeReader,
    codec::decode_record,
    grant::{
        PACK_DIR, PROFILE_DIR, READER_DIR, RECIPIENT_FILE, ReadGrant, ScopedRecipient, ScopedVolume,
    },
    keys::CATALOG_SESSION_INDEX,
    native::{Engine, NativeSiphon, NativeVolumeStore, VolumeReadAccess, load_pack_library},
};
use zeroize::Zeroizing;

use crate::{
    projection::{SessionProjection, read_session},
    records::CATALOG_SESSION_INDEX as INDEX_SCHEMA,
};

const MAX_GRANT_BYTES: u64 = 3 * 1024 * 1024;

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
        let ScopedRecipient { authority, seed } =
            ScopedRecipient::decode(record.as_ref()).map_err(|_| Error::Grant)?;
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

    /// Load the Session projections for which this reader has a pack grant.
    pub async fn read_sessions(
        &self,
        now_ms: u64,
        tail_per_proc: usize,
    ) -> Result<Vec<SessionProjection>, Error> {
        let catalog = self.open_volume(ScopedVolume::Catalog)?;
        let view = catalog
            .open_view(catalog.volume_id(Volume::Catalog))
            .await?;
        let Some(sessions) = view.get(CATALOG_SESSION_INDEX).await? else {
            return Ok(Vec::new());
        };
        let sessions = INDEX_SCHEMA.decode(&sessions)?;
        let mut projections = Vec::new();
        for id in sessions {
            let store = match self.open_volume(ScopedVolume::Session(id.0)) {
                Ok(store) => store,
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            projections.push(read_session(&store, id, tail_per_proc, now_ms).await?);
        }
        Ok(projections)
    }
}
