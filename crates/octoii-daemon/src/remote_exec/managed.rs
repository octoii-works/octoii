use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Write as _},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

use bytes::Bytes;
use siphon_sandbox::{
    LocalExecutor, Result, SandboxError,
    remote::{
        AuthenticatedExecSession, ManagedExecConfig, ManagedExecJournal, ManagedExecRecord,
        ManagedExecServer, RemoteEffectKey, RemoteError, RemoteFrame, RemoteRequest,
        RemoteResponse, StartAuthorization,
    },
};
use siphon_store::{ApprovalContext, DeviceId, ScopeId, SignedApproval};
use tokio::sync::Mutex;

const MAX_RECORDS: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
type Server = ManagedExecServer<LocalExecutor, Approvers, Journal>;

pub(crate) struct LeaseGrant {
    pub(crate) host: DeviceId,
    pub(crate) epoch: u64,
    pub(crate) now_ms: u64,
    pub(crate) approvers: HashSet<DeviceId>,
    pub(crate) journal: PathBuf,
}

#[derive(Default)]
pub(super) struct ManagedExecutions {
    scopes: Mutex<HashMap<ScopeId, Arc<Mutex<Option<ManagedScope>>>>>,
}

struct ManagedScope {
    workspace: String,
    server: Server,
    authorization: Arc<std::sync::RwLock<HashSet<DeviceId>>>,
}

impl ManagedExecutions {
    pub(super) async fn dispatch(
        &self,
        scope: ScopeId,
        workspace: &str,
        executor: LocalExecutor,
        lease: LeaseGrant,
        wire: Bytes,
    ) -> Result<Bytes> {
        let frame = RemoteFrame::decode(wire)?;
        let RemoteFrame::Request { id, request } = &frame else {
            return Err(SandboxError::Invalid("expected managed execution request"));
        };
        let id = *id;
        let effect = match request {
            RemoteRequest::StartManaged { key, .. }
            | RemoteRequest::Attach { key }
            | RemoteRequest::Poll { key }
            | RemoteRequest::Reap { key, .. } => key,
        };
        let reject = |error| {
            RemoteFrame::Response {
                id,
                response: RemoteResponse::Error(error),
            }
            .encode()
        };
        if effect.scope_id != scope.0
            || effect.idempotency_key
                != octoii_runtime::managed_idempotency_key(lease.host, effect.effect_id)
        {
            return reject(RemoteError::Unauthorized);
        }
        let entry = {
            let mut scopes = self.scopes.lock().await;
            Arc::clone(scopes.entry(scope).or_default())
        };
        let mut slot = entry.lock().await;
        if slot.is_none() {
            let authorization = Arc::new(std::sync::RwLock::new(HashSet::new()));
            let journal = Journal::open(&lease.journal, scope, workspace)?;
            let records = journal.load()?;
            let config = ManagedExecConfig {
                scope_id: scope.0,
                fencing_epoch: lease.epoch,
                max_records: MAX_RECORDS,
            };
            let server = match Server::restore(
                config,
                executor,
                Approvers(Arc::clone(&authorization)),
                journal,
                records,
            ) {
                Ok(server) => server,
                Err(error) => return reject(error),
            };
            *slot = Some(ManagedScope {
                workspace: workspace.into(),
                server,
                authorization,
            });
        }
        let slot = slot.as_mut().unwrap();
        if slot.workspace != workspace {
            return reject(RemoteError::Fenced);
        }
        *slot
            .authorization
            .write()
            .map_err(|_| io::Error::other("managed approval policy lock poisoned"))? =
            lease.approvers;
        if let Err(error) = slot.server.advance_epoch(lease.epoch) {
            return reject(error);
        }
        slot.server
            .handle(
                AuthenticatedExecSession {
                    scope_id: scope.0,
                    fencing_epoch: lease.epoch,
                },
                frame,
                lease.now_ms,
            )
            .await?
            .encode()
    }
}

struct Approvers(Arc<std::sync::RwLock<HashSet<DeviceId>>>);

impl StartAuthorization for Approvers {
    fn authorize(
        &mut self,
        key: &RemoteEffectKey,
        action_digest: [u8; 32],
        encoded_approval: &[u8],
        trusted_now_ms: u64,
    ) -> std::result::Result<(), RemoteError> {
        let approval =
            SignedApproval::decode(encoded_approval).map_err(|_| RemoteError::Unauthorized)?;
        if !self
            .0
            .read()
            .is_ok_and(|signers| signers.contains(&approval.writer))
        {
            return Err(RemoteError::Unauthorized);
        }
        approval
            .verify(
                &ApprovalContext {
                    scope_id: ScopeId(key.scope_id),
                    epoch: key.fencing_epoch,
                    effect_id: key.effect_id,
                    action_digest,
                    signer: approval.writer,
                },
                trusted_now_ms,
            )
            .map_err(|_| RemoteError::Unauthorized)
    }
}

struct Journal {
    directory: PathBuf,
    scope: ScopeId,
}

impl Journal {
    fn open(root: &Path, scope: ScopeId, workspace: &str) -> Result<Self> {
        fs::create_dir_all(root)?;
        if let Some(parent) = root.parent() {
            File::open(parent)?.sync_all()?;
        }
        let directory = root.join(hex::encode(scope.0));
        fs::create_dir_all(&directory)?;
        File::open(root)?.sync_all()?;
        let binding = directory.join("workspace");
        match fs::read_to_string(&binding) {
            Ok(current) if current == workspace => {}
            Ok(_) => return Err(SandboxError::Invalid("managed scope workspace changed")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Self::write_atomic(&directory, &binding, workspace.as_bytes())?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(Self { directory, scope })
    }

    fn load(&self) -> Result<Vec<ManagedExecRecord>> {
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let path = entry.path();
            if path
                .extension()
                .is_none_or(|extension| extension != "receipt")
            {
                continue;
            }
            if records.len() == MAX_RECORDS.get() {
                return Err(SandboxError::Overflow);
            }
            let file = File::open(&path)?;
            let mut bytes = Vec::new();
            use std::io::Read as _;
            file.take(257).read_to_end(&mut bytes)?;
            if bytes.len() > 256 || !bytes.starts_with(b"OXE1") || bytes.len() < 60 {
                return Err(SandboxError::Invalid("invalid managed receipt"));
            }
            let mut effect_id = [0; 16];
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or(SandboxError::Invalid("invalid managed receipt name"))?;
            hex::decode_to_slice(stem, &mut effect_id)
                .map_err(|_| SandboxError::Invalid("invalid managed receipt name"))?;
            let idempotency_key = bytes[4..20].try_into().unwrap();
            let fencing_epoch = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
            let action_digest = bytes[28..60].try_into().unwrap();
            let frame = RemoteFrame::decode(Bytes::from(bytes).slice(60..))?;
            let RemoteFrame::Response {
                id: 0,
                response: RemoteResponse::Managed(status),
            } = frame
            else {
                return Err(SandboxError::Invalid("invalid managed receipt status"));
            };
            records.push(ManagedExecRecord {
                key: RemoteEffectKey {
                    scope_id: self.scope.0,
                    effect_id,
                    idempotency_key,
                    fencing_epoch,
                },
                action_digest,
                status,
            });
        }
        Ok(records)
    }

    fn write_atomic(directory: &Path, path: &Path, data: &[u8]) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(data)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}

impl ManagedExecJournal for Journal {
    fn persist(&mut self, record: &ManagedExecRecord) -> Result<()> {
        let status = RemoteFrame::Response {
            id: 0,
            response: RemoteResponse::Managed(record.status),
        }
        .encode()?;
        let mut data = Vec::with_capacity(60 + status.len());
        data.extend_from_slice(b"OXE1");
        data.extend_from_slice(&record.key.idempotency_key);
        data.extend_from_slice(&record.key.fencing_epoch.to_le_bytes());
        data.extend_from_slice(&record.action_digest);
        data.extend_from_slice(&status);
        let path = self
            .directory
            .join(format!("{}.receipt", hex::encode(record.key.effect_id)));
        Self::write_atomic(&self.directory, &path, &data)
    }
}
