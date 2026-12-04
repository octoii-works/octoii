use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read as _, Write as _},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
    task::{Context, Poll},
};

use bytes::Bytes;
use octoii_runtime::remote_exec::{MAX_WORKSPACE_ID_LEN, checkout_action_digest};
use siphon_sandbox::{
    LocalExecutor, PtySize, Result, SandboxError,
    remote::{
        AuthenticatedExecSession, LaunchMode, ManagedExecConfig, ManagedExecJournal,
        ManagedExecRecord, ManagedExecServer, ManagedState, OutputChunk, OutputStream,
        RemoteEffectKey, RemoteError, RemoteExecConnection, RemoteFrame, RemoteOutputEvent,
        RemoteRequest, RemoteResponse, StartAuthorization,
    },
};
use siphon_store::{ApprovalContext, DeviceId, ScopeId, SignedApproval};
use tokio::sync::Mutex;

const OUTPUT_CAPACITY: NonZeroUsize = NonZeroUsize::new(256 * 1024).unwrap();
const MAX_RECORDS: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
type Server = ManagedExecServer<LocalExecutor, Approvers, DispatchLog>;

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

#[derive(Clone, Debug, Eq, PartialEq)]
struct Binding {
    workspace: String,
    // Path-only journals from before checkout fencing have no trusted generation.
    generation: Option<[u8; 32]>,
}

struct ManagedScope {
    binding: Binding,
    historical: History,
    server: Server,
    authorization: Arc<std::sync::RwLock<HashSet<DeviceId>>>,
}

type History = HashMap<[u8; 16], HistoricalReceipt>;

pub(super) struct OutputConnection {
    session: AuthenticatedExecSession,
    connection: RemoteExecConnection,
    subscriptions: HashMap<u64, RemoteEffectKey>,
}

impl OutputConnection {
    pub(super) fn new(scope: ScopeId, epoch: u64) -> Self {
        let session = AuthenticatedExecSession {
            scope_id: scope.0,
            fencing_epoch: epoch,
        };
        Self {
            session,
            connection: RemoteExecConnection::new(session),
            subscriptions: HashMap::new(),
        }
    }

    pub(super) fn epoch(&self) -> u64 {
        self.session.fencing_epoch
    }

    pub(super) fn poll_output(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<(RemoteEffectKey, RemoteFrame)> {
        self.connection.poll_output(cx).map(|frame| {
            let RemoteFrame::Push {
                subscription,
                event,
            } = &frame
            else {
                unreachable!("Siphon output frames are pushes");
            };
            let key = self.subscriptions[subscription];
            if matches!(event, RemoteOutputEvent::Error(_))
                || matches!(event, RemoteOutputEvent::Chunk(chunk) if chunk.eof)
            {
                self.subscriptions.remove(subscription);
            }
            (key, frame)
        })
    }
}

impl ManagedExecutions {
    pub(super) async fn dispatch(
        &self,
        connection: &mut OutputConnection,
        workspace: &str,
        generation: [u8; 32],
        executor: LocalExecutor,
        lease: LeaseGrant,
        frame: RemoteFrame,
    ) -> Result<RemoteFrame> {
        let RemoteFrame::Request { id, request } = &frame else {
            return Err(SandboxError::Invalid("expected managed execution request"));
        };
        let id = *id;
        let reject = |error| RemoteFrame::Response {
            id,
            response: RemoteResponse::Error(error),
        };
        if connection.epoch() != lease.epoch {
            return Ok(reject(RemoteError::Fenced {
                current_epoch: lease.epoch,
            }));
        }
        let scope = ScopeId(connection.session.scope_id);
        let effect = match *request {
            RemoteRequest::StartManaged { key, .. }
            | RemoteRequest::Attach { key }
            | RemoteRequest::Poll { key }
            | RemoteRequest::Reap { key, .. }
            | RemoteRequest::ReadOutput { key, .. }
            | RemoteRequest::SubscribeOutput { key, .. }
            | RemoteRequest::WriteStdin { key, .. }
            | RemoteRequest::Resize { key, .. } => Some(key),
            RemoteRequest::GrantOutput { .. } | RemoteRequest::UnsubscribeOutput { .. } => None,
        };
        if effect.is_some_and(|key| {
            key.scope_id != scope.0
                || key.idempotency_key
                    != octoii_runtime::managed_idempotency_key(lease.host, key.effect_id)
        }) {
            return Ok(reject(RemoteError::Unauthorized));
        }
        if effect.is_some_and(|key| key.fencing_epoch > lease.epoch) {
            return Ok(reject(RemoteError::Fenced {
                current_epoch: lease.epoch,
            }));
        }
        let (subscribe, unsubscribe, checkpoint) = match *request {
            RemoteRequest::SubscribeOutput {
                key, subscription, ..
            } => (Some((subscription, key)), None, None),
            RemoteRequest::UnsubscribeOutput { subscription } => (None, Some(subscription), None),
            // Persist the watermark before releasing any bytes to the caller.
            RemoteRequest::ReadOutput { key, .. } => (None, None, Some(key)),
            _ => (None, None, None),
        };
        let entry = {
            let mut scopes = self.scopes.lock().await;
            Arc::clone(scopes.entry(scope).or_default())
        };
        let mut slot = entry.lock().await;
        let binding = Binding {
            workspace: workspace.into(),
            generation: Some(generation),
        };
        if slot
            .as_ref()
            .is_none_or(|current| current.binding != binding)
        {
            // Drop the original process handles before interpreting journaled
            // running identities as orphans in the newly selected checkout.
            slot.take();
            let authorization = Arc::new(std::sync::RwLock::new(HashSet::new()));
            let journal = DispatchLog::open(&lease.journal, scope, binding.clone())?;
            let (records, historical) = journal.load()?;
            let config = ManagedExecConfig {
                scope_id: scope.0,
                fencing_epoch: lease.epoch,
                max_records: NonZeroUsize::new(MAX_RECORDS.get() - historical.len())
                    .unwrap_or(NonZeroUsize::MIN),
                output_capacity: OUTPUT_CAPACITY,
            };
            let server = match Server::restore(
                config,
                executor,
                Approvers {
                    signers: Arc::clone(&authorization),
                    generation,
                },
                journal,
                records,
            ) {
                Ok(server) => server,
                Err(error) => return Ok(reject(error)),
            };
            *slot = Some(ManagedScope {
                binding,
                historical,
                server,
                authorization,
            });
        }
        let slot = slot.as_mut().unwrap();
        let advanced = slot.server.advance_epoch(lease.epoch);
        if let Err(RemoteError::Fenced { current_epoch }) = advanced
            && current_epoch > lease.epoch
        {
            return Ok(reject(RemoteError::Fenced { current_epoch }));
        }
        if let Some((key, receipt)) = effect.and_then(|key| {
            slot.historical
                .get(&key.effect_id)
                .map(|receipt| (key, receipt))
        }) {
            return Ok(RemoteFrame::Response {
                id,
                response: receipt
                    .dispatch(workspace, key, request)
                    .unwrap_or_else(RemoteResponse::Error),
            });
        }
        if slot.historical.len() == MAX_RECORDS.get()
            && matches!(request, RemoteRequest::StartManaged { .. })
        {
            return Ok(reject(RemoteError::Capacity));
        }
        *slot
            .authorization
            .write()
            .map_err(|_| io::Error::other("managed approval policy lock poisoned"))? =
            lease.approvers;
        if let Err(error) = advanced
            && !matches!(
                request,
                RemoteRequest::Attach { .. } | RemoteRequest::Poll { .. }
            )
        {
            return Ok(reject(error));
        }
        let reply = slot
            .server
            .handle(&mut connection.connection, frame, lease.now_ms)
            .await?;
        match &reply {
            RemoteFrame::Response {
                response: RemoteResponse::Ack,
                ..
            } => {
                if let Some((subscription, key)) = subscribe {
                    connection.subscriptions.insert(subscription, key);
                }
                if let Some(subscription) = unsubscribe {
                    connection.subscriptions.remove(&subscription);
                }
            }
            RemoteFrame::Response {
                response: RemoteResponse::Output(_),
                ..
            } => {
                if let Some(key) = checkpoint {
                    let checkpoint = RemoteFrame::Request {
                        id,
                        request: RemoteRequest::Poll { key },
                    };
                    let checkpoint = slot
                        .server
                        .handle(&mut connection.connection, checkpoint, lease.now_ms)
                        .await?;
                    if let RemoteFrame::Response {
                        response: RemoteResponse::Error(_),
                        ..
                    } = checkpoint
                    {
                        return Ok(checkpoint);
                    }
                }
            }
            _ => {}
        }
        Ok(reply)
    }
}

struct Approvers {
    signers: Arc<std::sync::RwLock<HashSet<DeviceId>>>,
    generation: [u8; 32],
}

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
            .signers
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
                    action_digest: checkout_action_digest(self.generation, action_digest),
                    signer: approval.writer,
                },
                trusted_now_ms,
            )
            .map_err(|_| RemoteError::Unauthorized)
    }
}

struct DispatchLog {
    directory: PathBuf,
    scope: ScopeId,
    binding: Binding,
}

struct HistoricalReceipt {
    workspace: String,
    record: ManagedExecRecord,
}

impl HistoricalReceipt {
    fn dispatch(
        &self,
        workspace: &str,
        key: RemoteEffectKey,
        request: &RemoteRequest,
    ) -> std::result::Result<RemoteResponse, RemoteError> {
        if self.workspace != workspace {
            return Err(RemoteError::Unauthorized);
        }
        if self.record.key != key {
            return Err(RemoteError::IdentityConflict);
        }
        let mut status = self.record.status;
        if let ManagedState::Running(process) = status.state {
            status.state = ManagedState::Orphaned(process);
        }
        match *request {
            RemoteRequest::Attach { .. } | RemoteRequest::Poll { .. } => {
                Ok(RemoteResponse::Managed(status))
            }
            RemoteRequest::ReadOutput { stream, offset, .. } => {
                let total_bytes = match stream {
                    OutputStream::Stdout => status.output.stdout_bytes,
                    OutputStream::Stderr => status.output.stderr_bytes,
                    OutputStream::Terminal => status.output.terminal_bytes,
                };
                if offset > total_bytes {
                    return Err(RemoteError::Invalid("output offset is out of range".into()));
                }
                Ok(RemoteResponse::Output(OutputChunk {
                    stream,
                    offset: total_bytes,
                    next_offset: total_bytes,
                    base_offset: total_bytes,
                    total_bytes,
                    eof: true,
                    data: Bytes::new(),
                }))
            }
            _ => Err(RemoteError::IdentityConflict),
        }
    }
}

impl DispatchLog {
    fn open(root: &Path, scope: ScopeId, binding: Binding) -> Result<Self> {
        fs::create_dir_all(root)?;
        if let Some(parent) = root.parent() {
            File::open(parent)?.sync_all()?;
        }
        let directory = root.join(hex::encode(scope.0));
        fs::create_dir_all(&directory)?;
        File::open(root)?.sync_all()?;
        Ok(Self {
            directory,
            scope,
            binding,
        })
    }

    fn load(&self) -> Result<(Vec<ManagedExecRecord>, History)> {
        let mut historical = HashMap::new();
        let mut records = Vec::new();
        let mut legacy_workspace = None;
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let path = entry.path();
            if path
                .extension()
                .is_none_or(|extension| extension != "receipt")
            {
                continue;
            }
            if records.len() + historical.len() == MAX_RECORDS.get() {
                return Err(SandboxError::Overflow);
            }
            let file = File::open(&path)?;
            let mut bytes = Vec::new();
            const LIMIT: usize = 256 + 34 + MAX_WORKSPACE_ID_LEN;
            file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > LIMIT || bytes.len() < 65 {
                return Err(SandboxError::Invalid("invalid managed receipt"));
            }
            let mut dispatch_id = [0; 16];
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or(SandboxError::Invalid("invalid managed receipt name"))?;
            hex::decode_to_slice(stem, &mut dispatch_id)
                .map_err(|_| SandboxError::Invalid("invalid managed receipt name"))?;
            let idempotency_key = bytes[4..20].try_into().unwrap();
            let fencing_epoch = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
            let action_digest = bytes[28..60].try_into().unwrap();
            let mode = match bytes[60..65] {
                [0, 0, 0, 0, 0] => LaunchMode::Pipes,
                [1, r0, r1, c0, c1] => LaunchMode::Pty(PtySize {
                    rows: u16::from_le_bytes([r0, r1]),
                    cols: u16::from_le_bytes([c0, c1]),
                }),
                _ => return Err(SandboxError::Invalid("invalid managed receipt launch mode")),
            };
            let (owner, status_offset) = match &bytes[..4] {
                b"OXE3" => {
                    if legacy_workspace.is_none() {
                        let mut workspace = String::new();
                        File::open(self.directory.join("workspace"))?
                            .take(MAX_WORKSPACE_ID_LEN as u64 + 1)
                            .read_to_string(&mut workspace)?;
                        if workspace.is_empty() || workspace.len() > MAX_WORKSPACE_ID_LEN {
                            return Err(SandboxError::Invalid("invalid receipt workspace"));
                        }
                        legacy_workspace = Some(workspace);
                    }
                    (
                        Binding {
                            workspace: legacy_workspace.as_ref().unwrap().clone(),
                            generation: None,
                        },
                        65,
                    )
                }
                b"OXE4" => {
                    let length = *bytes
                        .get(65)
                        .ok_or(SandboxError::Invalid("missing receipt workspace"))?
                        as usize;
                    let end = 66 + length;
                    let workspace = bytes
                        .get(66..end)
                        .and_then(|id| std::str::from_utf8(id).ok())
                        .filter(|id| !id.is_empty() && id.len() <= MAX_WORKSPACE_ID_LEN)
                        .ok_or(SandboxError::Invalid("invalid receipt workspace"))?;
                    let (generation, end) = match bytes.get(end) {
                        Some(0) => (None, end + 1),
                        Some(1) => (
                            Some(
                                bytes
                                    .get(end + 1..end + 33)
                                    .ok_or(SandboxError::Invalid("missing receipt generation"))?
                                    .try_into()
                                    .unwrap(),
                            ),
                            end + 33,
                        ),
                        _ => return Err(SandboxError::Invalid("invalid receipt generation")),
                    };
                    (
                        Binding {
                            workspace: workspace.into(),
                            generation,
                        },
                        end,
                    )
                }
                _ => return Err(SandboxError::Invalid("invalid receipt version")),
            };
            let frame = RemoteFrame::decode(Bytes::from(bytes).slice(status_offset..))?;
            let RemoteFrame::Response {
                id: 0,
                response: RemoteResponse::Managed(status),
            } = frame
            else {
                return Err(SandboxError::Invalid("invalid managed receipt status"));
            };
            let record = ManagedExecRecord {
                key: RemoteEffectKey {
                    scope_id: self.scope.0,
                    effect_id: dispatch_id,
                    idempotency_key,
                    fencing_epoch,
                },
                action_digest,
                mode,
                status,
            };
            if owner == self.binding {
                records.push(record);
            } else {
                historical.insert(
                    dispatch_id,
                    HistoricalReceipt {
                        workspace: owner.workspace,
                        record,
                    },
                );
            }
        }
        Ok((records, historical))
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

impl ManagedExecJournal for DispatchLog {
    fn persist(&mut self, record: &ManagedExecRecord) -> Result<()> {
        let status = RemoteFrame::Response {
            id: 0,
            response: RemoteResponse::Managed(record.status),
        }
        .encode()?;
        let mut data = Vec::with_capacity(65 + status.len());
        data.extend_from_slice(b"OXE4");
        data.extend_from_slice(&record.key.idempotency_key);
        data.extend_from_slice(&record.key.fencing_epoch.to_le_bytes());
        data.extend_from_slice(&record.action_digest);
        match record.mode {
            LaunchMode::Pipes => data.extend_from_slice(&[0; 5]),
            LaunchMode::Pty(size) => {
                data.push(1);
                data.extend_from_slice(&size.rows.to_le_bytes());
                data.extend_from_slice(&size.cols.to_le_bytes());
            }
        }
        let owner = &self.binding;
        data.push(
            owner
                .workspace
                .len()
                .try_into()
                .map_err(|_| SandboxError::Overflow)?,
        );
        data.extend_from_slice(owner.workspace.as_bytes());
        match owner.generation {
            Some(generation) => {
                data.push(1);
                data.extend_from_slice(&generation);
            }
            None => data.push(0),
        }
        data.extend_from_slice(&status);
        let path = self
            .directory
            .join(format!("{}.receipt", hex::encode(record.key.effect_id)));
        Self::write_atomic(&self.directory, &path, &data)
    }
}
