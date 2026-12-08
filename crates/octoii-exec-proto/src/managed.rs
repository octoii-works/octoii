//! Reconciliation for a managed executor scoped to an authenticated lease.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};

use bytes::Bytes;

use octoii_sandbox::{ChildProcess, ProcessIdentity, PtySize, Result, SandboxError};

use crate::{
    client::ManagedOutput,
    frame::{
        LaunchMode, ManagedLaunch, ManagedState, ManagedStatus, OutputChunk, OutputWatermarks,
        RemoteEffectKey, RemoteError, RemoteFrame, RemoteOutputEvent, RemoteRequest,
        RemoteResponse, start_action_digest, validate_pty_size,
    },
    output::{ProcessOutput, Subscription},
};

type RemoteResult<T> = std::result::Result<T, RemoteError>;

const MAX_CONNECTION_SUBSCRIPTIONS: usize = 16;

/// The authenticated lease attached to a connection by the trusted host.
/// Never construct this from fields in a RemoteExec request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthenticatedExecSession {
    pub scope_id: [u8; 16],
    pub fencing_epoch: u64,
}

/// Per-connection authentication and output credits. Dropping it releases all
/// subscriptions. The host places push frames on the same authenticated
/// connection and polls only when it can buffer another frame.
pub struct RemoteExecConnection {
    session: AuthenticatedExecSession,
    subscriptions: BTreeMap<u64, Subscription>,
    last_output: u64,
    controller: Option<(RemoteEffectKey, Arc<()>)>,
}

impl RemoteExecConnection {
    pub fn new(session: AuthenticatedExecSession) -> Self {
        Self {
            session,
            subscriptions: BTreeMap::new(),
            last_output: u64::MAX,
            controller: None,
        }
    }

    pub fn session(&self) -> AuthenticatedExecSession {
        self.session
    }

    fn controls(&self, key: RemoteEffectKey, terminal: &TerminalSlot) -> bool {
        self.controller.as_ref().is_some_and(|(held, token)| {
            *held == key && Weak::ptr_eq(&terminal.controller, &Arc::downgrade(token))
        })
    }

    /// Return a single ready push frame, or register for pipe activity, credit
    /// or lease revocation. The server remains available for requests while
    /// the transport awaits output.
    pub fn poll_output(&mut self, cx: &mut Context<'_>) -> Poll<RemoteFrame> {
        self.poll_event(cx).map(|output| RemoteFrame::Push {
            subscription: output.subscription,
            event: output.event,
        })
    }

    pub(crate) fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<ManagedOutput> {
        let after = self.last_output;
        let first = poll_ready(
            self.subscriptions.range_mut((Excluded(after), Unbounded)),
            cx,
        );
        let Some((subscription, result)) =
            first.or_else(|| poll_ready(self.subscriptions.range_mut(..=after), cx))
        else {
            return Poll::Pending;
        };
        self.last_output = subscription;
        let finished = result.as_ref().map_or(true, |chunk| chunk.eof);
        if finished {
            self.subscriptions.remove(&subscription);
        }
        Poll::Ready(ManagedOutput {
            subscription,
            event: match result {
                Ok(chunk) => RemoteOutputEvent::Chunk(chunk),
                Err(error) => RemoteOutputEvent::Error(error),
            },
        })
    }
}

fn poll_ready<'a>(
    mut subscriptions: impl Iterator<Item = (&'a u64, &'a mut Subscription)>,
    cx: &mut Context<'_>,
) -> Option<(u64, RemoteResult<OutputChunk>)> {
    subscriptions.find_map(|(&id, subscription)| match subscription.poll(cx) {
        Poll::Ready(result) => Some((id, result)),
        Poll::Pending => None,
    })
}

/// One managed server owns the records for a scope and fences starts using
/// a lease epoch supplied by its host.
pub struct ManagedExecConfig {
    pub scope_id: [u8; 16],
    pub fencing_epoch: u64,
    /// Includes terminal records. Exhaustion rejects new starts instead of
    /// forgetting retry receipts.
    pub max_records: NonZeroUsize,
    /// Retained bytes per output stream for each effect.
    pub output_capacity: NonZeroUsize,
}

/// Authorization configured by the host. The digest is calculated by the
/// server from the exact effect key and launch it will pass to the executor.
pub trait StartAuthorization {
    fn authorize(
        &mut self,
        key: &RemoteEffectKey,
        action_digest: [u8; 32],
        encoded_approval: &[u8],
        trusted_now_ms: u64,
    ) -> RemoteResult<()>;
}

/// A journal record contains no command bytes or approval secrets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManagedExecRecord {
    pub key: RemoteEffectKey,
    pub action_digest: [u8; 32],
    pub mode: LaunchMode,
    pub status: ManagedStatus,
}

/// Replace the record for an effect before returning. A restart-safe host
/// persists this update before returning success and restores all records
/// from its trusted journal before serving traffic.
pub trait ManagedExecJournal {
    fn persist(&mut self, record: &ManagedExecRecord) -> Result<()>;
}

#[cfg(test)]
pub(crate) struct VolatileExecJournal;

#[cfg(test)]
impl ManagedExecJournal for VolatileExecJournal {
    fn persist(&mut self, _record: &ManagedExecRecord) -> Result<()> {
        Ok(())
    }
}

/// Execute one managed launch with the supplied, bounded output sink.
#[allow(async_fn_in_trait)]
pub trait ManagedProcessExecutor {
    type Process: ManagedProcess + 'static;

    async fn spawn_managed(
        &self,
        launch: ManagedLaunch,
        output: ProcessOutput,
    ) -> Result<Self::Process>;
}

/// The optional live terminal operations of a managed process.
pub trait ManagedProcess: ChildProcess {
    fn write_stdin(&mut self, _data: &[u8]) -> Result<usize> {
        Err(SandboxError::Unsupported(
            "process has no managed terminal input",
        ))
    }

    fn inject_terminal_line(&mut self, _line: &[u8]) -> Result<()> {
        Err(SandboxError::Unsupported(
            "process has no visible canonical terminal input",
        ))
    }

    fn resize_pty(&mut self, _size: PtySize) -> Result<()> {
        Err(SandboxError::Unsupported("process has no managed terminal"))
    }
}

type OrphanReaper = fn(ProcessIdentity) -> Result<()>;

/// Scoped RemoteExec dispatcher. All process operations refer to its stored
/// effect key and exact process identity. It owns live OS process handles
/// independently of the client's connection.
///
/// Run one authoritative server per scope. Provide the trusted lease epoch
/// and restore its journal before accepting connections. A crash before a
/// running identity can be recorded leaves an interrupted reservation and
/// fences newer epochs until the host confirms the launch is stopped.
pub struct ManagedExecServer<E: ManagedProcessExecutor, A, J> {
    config: ManagedExecConfig,
    executor: E,
    authorization: A,
    journal: J,
    effects: BTreeMap<[u8; 16], Entry<E::Process>>,
    idempotency_keys: BTreeSet<[u8; 16]>,
    orphan_reaper: OrphanReaper,
    lease_epoch: Arc<AtomicU64>,
}

impl<E, A, J> ManagedExecServer<E, A, J>
where
    E: ManagedProcessExecutor,
    A: StartAuthorization,
    J: ManagedExecJournal,
{
    pub fn new(config: ManagedExecConfig, executor: E, authorization: A, journal: J) -> Self {
        Self {
            lease_epoch: Arc::new(AtomicU64::new(config.fencing_epoch)),
            config,
            executor,
            authorization,
            journal,
            effects: BTreeMap::new(),
            idempotency_keys: BTreeSet::new(),
            orphan_reaper: platform_reaper,
        }
    }

    /// Restore records from trusted storage. An acknowledged running process
    /// whose handle was lost becomes an orphan. The server only reaps such
    /// processes by an identity previously captured and recorded by the host.
    pub fn restore(
        config: ManagedExecConfig,
        executor: E,
        authorization: A,
        journal: J,
        records: impl IntoIterator<Item = ManagedExecRecord>,
    ) -> RemoteResult<Self> {
        let mut server = Self::new(config, executor, authorization, journal);
        for record in records {
            server.check_key(&record.key)?;
            let watermarks = record.status.output;
            match record.mode {
                LaunchMode::Pipes if watermarks.terminal_bytes != 0 => {
                    return Err(RemoteError::Invalid(
                        "pipe record has terminal output".into(),
                    ));
                }
                LaunchMode::Pty(size) => {
                    validate_pty_size(size).map_err(remote_error)?;
                    if watermarks.stdout_bytes != 0 || watermarks.stderr_bytes != 0 {
                        return Err(RemoteError::Invalid(
                            "terminal record has split output".into(),
                        ));
                    }
                }
                LaunchMode::Pipes => {}
            }
            if record
                .status
                .state
                .process()
                .is_some_and(|process| !valid_process(process))
            {
                return Err(RemoteError::ProcessChanged);
            }
            let state = match record.status.state {
                ManagedState::Running(process) => {
                    Execution::Observed(ManagedState::Orphaned(process))
                }
                state => Execution::Observed(state),
            };
            server.reserve(Entry {
                key: record.key,
                action_digest: record.action_digest,
                mode: record.mode,
                terminal: TerminalSlot::new(record.mode),
                state,
                output: ProcessOutput::closed(server.config.output_capacity, record.status.output),
                published: Some(record.status),
            })?;
        }
        Ok(server)
    }

    /// Supply a trusted platform-specific orphan reaper that verifies the full
    /// process identity before signaling.
    pub fn with_orphan_reaper(mut self, reaper: OrphanReaper) -> Self {
        self.orphan_reaper = reaper;
        self
    }

    pub fn executor_mut(&mut self) -> &mut E {
        &mut self.executor
    }

    /// Reconcile completion from the host's maintenance loop without a client.
    /// A completed process is recorded before callers publish its receipt.
    pub fn refresh_owned(&mut self) -> RemoteResult<()> {
        let mut first_error = None;
        for entry in self.effects.values_mut() {
            let reconcile = entry.refresh().and_then(|()| {
                if matches!(entry.state.status(), ManagedState::Exited { .. }) {
                    entry.flush(&mut self.journal)?;
                }
                Ok(())
            });
            if let Err(error) = reconcile {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// An unresolved launch prevents replacing the executor's checkout.
    pub fn has_unresolved(&self) -> bool {
        self.effects.values().any(|entry| {
            matches!(
                entry.state.status(),
                ManagedState::Interrupted | ManagedState::Running(_) | ManagedState::Orphaned(_)
            )
        })
    }

    /// Install a lease epoch without terminating any managed processes.
    /// The host can then reconcile the particular effect it was authorized to stop.
    pub fn fence_epoch(&mut self, epoch: u64) -> RemoteResult<()> {
        if epoch < self.config.fencing_epoch {
            return Err(self.fenced());
        }
        self.config.fencing_epoch = epoch;
        self.lease_epoch.store(epoch, Ordering::Release);
        for entry in self
            .effects
            .values()
            .filter(|entry| entry.key.fencing_epoch < epoch)
        {
            entry.output.fence(epoch);
        }
        Ok(())
    }

    /// Install a lease epoch learned by the trusted host, then fence every
    /// stale process. If any cleanup fails, the new epoch still applies.
    /// Calling again with the same epoch retries unfinished cleanup.
    pub fn advance_epoch(&mut self, epoch: u64) -> RemoteResult<usize> {
        self.fence_epoch(epoch)?;
        let mut failure = None;
        let mut count = 0;
        for entry in self.effects.values_mut() {
            if entry.key.fencing_epoch >= epoch {
                continue;
            }
            let status = entry.state.status();
            let result = match status {
                ManagedState::Running(process) | ManagedState::Orphaned(process) => entry
                    .reap(process, self.orphan_reaper)
                    .and_then(|()| entry.flush(&mut self.journal)),
                ManagedState::Interrupted => Err(RemoteError::Fenced {
                    current_epoch: epoch,
                }),
                _ => entry.flush(&mut self.journal),
            };
            match result {
                Ok(result)
                    if matches!(result.state, ManagedState::Reaped(_))
                        && !matches!(status, ManagedState::Reaped(_)) =>
                {
                    count += 1;
                }
                Ok(_) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(count), Err)
    }

    /// Record a host-confirmed cleanup when a crash left no verifiable process
    /// identity. Only use this after the host has established that the launch
    /// left no running process. There is no remote request for this transition.
    pub fn confirm_interrupted_stopped(&mut self, key: &RemoteEffectKey) -> RemoteResult<()> {
        let (entry, journal) = self.entry(key)?;
        match entry.state.status() {
            ManagedState::Interrupted => {
                entry.state = Execution::Observed(ManagedState::Abandoned);
            }
            ManagedState::Abandoned => {}
            _ => return Err(RemoteError::IdentityConflict),
        }
        entry.flush(journal).map(|_| ())
    }

    /// Decode, dispatch, and encode one request on an authenticated connection.
    /// `now_ms` comes from the host clock and is used for approval expiry.
    pub async fn receive(
        &mut self,
        connection: &mut RemoteExecConnection,
        bytes: Bytes,
        now_ms: u64,
    ) -> Result<Bytes> {
        self.handle(connection, RemoteFrame::decode(bytes)?, now_ms)
            .await?
            .encode()
    }

    /// Dispatch one decoded request on the host-authenticated connection.
    pub async fn handle(
        &mut self,
        connection: &mut RemoteExecConnection,
        frame: RemoteFrame,
        now_ms: u64,
    ) -> Result<RemoteFrame> {
        let RemoteFrame::Request { id, request } = frame else {
            return Err(SandboxError::Invalid("expected remote execution request"));
        };
        let response = self.dispatch(connection, request, now_ms).await;
        Ok(RemoteFrame::Response {
            id,
            response: response.unwrap_or_else(RemoteResponse::Error),
        })
    }

    pub(crate) async fn dispatch(
        &mut self,
        connection: &mut RemoteExecConnection,
        request: RemoteRequest,
        now_ms: u64,
    ) -> RemoteResult<RemoteResponse> {
        let session = connection.session;
        if session.scope_id != self.config.scope_id {
            return Err(RemoteError::Unauthorized);
        }
        if session.fencing_epoch != self.config.fencing_epoch {
            return Err(self.fenced());
        }
        request.validate().map_err(remote_error)?;
        match request {
            RemoteRequest::StartManaged {
                key,
                launch,
                approval,
            } => self
                .start(key, launch, approval, now_ms)
                .await
                .map(RemoteResponse::Managed),
            RemoteRequest::Attach { key } | RemoteRequest::Poll { key } => {
                let (entry, journal) = self.entry(&key)?;
                entry.refresh()?;
                entry.flush(journal).map(RemoteResponse::Managed)
            }
            RemoteRequest::Reap { key, process } => {
                let reaper = self.orphan_reaper;
                let (entry, journal) = self.entry(&key)?;
                entry.reap(process, reaper)?;
                entry.flush(journal).map(RemoteResponse::Managed)
            }
            RemoteRequest::Stop { key, action_digest } => {
                let (entry, journal) = self.entry(&key)?;
                if entry.action_digest != action_digest {
                    return Err(RemoteError::IdentityConflict);
                }
                entry.stop_owned()?;
                entry.flush(journal).map(RemoteResponse::Managed)
            }
            RemoteRequest::ReadWorktreeDiff { .. } => Err(RemoteError::Unsupported(
                "worktree diff requires host authorization".into(),
            )),
            RemoteRequest::WriteStdin { key, data } => {
                let (child, terminal) = self.terminal(&key)?;
                if !connection.controls(key, terminal) {
                    return Err(RemoteError::Unauthorized);
                }
                let written = child.write_stdin(&data).map_err(remote_error)?;
                if written > data.len() {
                    return Err(RemoteError::Invalid(
                        "executor returned an invalid input count".into(),
                    ));
                }
                Ok(RemoteResponse::InputWritten(written as u32))
            }
            RemoteRequest::InjectTerminalLine { key, line } => {
                let (child, terminal) = self.terminal(&key)?;
                if terminal.controller.upgrade().is_some() {
                    return Err(RemoteError::IdentityConflict);
                }
                child.inject_terminal_line(&line).map_err(remote_error)?;
                Ok(RemoteResponse::Ack)
            }
            RemoteRequest::Resize { key, size } => {
                let (child, terminal) = self.terminal(&key)?;
                if !connection.controls(key, terminal) {
                    return Err(RemoteError::Unauthorized);
                }
                child.resize_pty(size).map_err(remote_error)?;
                terminal.size = size;
                Ok(RemoteResponse::Ack)
            }
            RemoteRequest::AttachTerminal { key, control } => {
                if !control {
                    return self
                        .terminal_size(&key)
                        .map(RemoteResponse::TerminalAttached);
                }
                let (_, terminal) = self.terminal(&key)?;
                if !connection.controls(key, terminal) {
                    if connection.controller.is_some() || terminal.controller.upgrade().is_some() {
                        return Err(RemoteError::IdentityConflict);
                    }
                    let token = Arc::new(());
                    terminal.controller = Arc::downgrade(&token);
                    connection.controller = Some((key, token));
                }
                Ok(RemoteResponse::TerminalAttached(terminal.size))
            }
            RemoteRequest::ReleaseTerminal { key } => {
                self.check_current_key(&key)?;
                if !connection
                    .controller
                    .as_ref()
                    .is_some_and(|(held, _)| *held == key)
                {
                    return Err(RemoteError::Unauthorized);
                }
                connection.controller = None;
                Ok(RemoteResponse::Ack)
            }
            RemoteRequest::ReadOutput {
                key,
                stream,
                offset,
                max_bytes,
            } => self
                .output_entry(&key)?
                .read(stream, offset, max_bytes)
                .map(RemoteResponse::Output),
            RemoteRequest::SubscribeOutput {
                key,
                stream,
                offset,
                subscription,
                credit,
            } => {
                if connection.subscriptions.contains_key(&subscription) {
                    return Err(RemoteError::IdentityConflict);
                }
                if connection.subscriptions.len() == MAX_CONNECTION_SUBSCRIPTIONS {
                    return Err(RemoteError::Capacity);
                }
                let lease_epoch = Arc::clone(&self.lease_epoch);
                let subscribed = self.output_entry(&key)?.subscribe(
                    stream,
                    offset,
                    credit,
                    lease_epoch,
                    key.fencing_epoch,
                )?;
                connection.subscriptions.insert(subscription, subscribed);
                Ok(RemoteResponse::Ack)
            }
            RemoteRequest::GrantOutput {
                subscription,
                credit,
            } => {
                connection
                    .subscriptions
                    .get_mut(&subscription)
                    .ok_or(RemoteError::UnknownEffect)?
                    .grant(credit)?;
                Ok(RemoteResponse::Ack)
            }
            RemoteRequest::UnsubscribeOutput { subscription } => {
                connection.subscriptions.remove(&subscription);
                Ok(RemoteResponse::Ack)
            }
        }
    }

    fn output_entry(&mut self, key: &RemoteEffectKey) -> RemoteResult<&ProcessOutput> {
        self.check_current_key(key)?;
        let (entry, _) = self.entry(key)?;
        Ok(&entry.output)
    }

    fn check_key(&self, key: &RemoteEffectKey) -> RemoteResult<()> {
        if key.scope_id != self.config.scope_id {
            return Err(RemoteError::Unauthorized);
        }
        if key.fencing_epoch > self.config.fencing_epoch {
            return Err(self.fenced());
        }
        Ok(())
    }

    fn fenced(&self) -> RemoteError {
        RemoteError::Fenced {
            current_epoch: self.config.fencing_epoch,
        }
    }

    fn check_current_key(&self, key: &RemoteEffectKey) -> RemoteResult<()> {
        self.check_key(key)?;
        if key.fencing_epoch != self.config.fencing_epoch {
            return Err(self.fenced());
        }
        Ok(())
    }

    fn terminal_size(&mut self, key: &RemoteEffectKey) -> RemoteResult<PtySize> {
        self.check_current_key(key)?;
        let (entry, journal) = self.entry(key)?;
        let size = entry
            .terminal
            .as_ref()
            .ok_or_else(|| RemoteError::Unsupported("managed process has no terminal".into()))?
            .size;
        entry.refresh()?;
        if matches!(
            entry.state,
            Execution::Owned { .. } | Execution::Observed(ManagedState::Exited { .. })
        ) {
            return Ok(size);
        }
        entry.flush(journal)?;
        Err(RemoteError::ProcessChanged)
    }

    fn terminal(
        &mut self,
        key: &RemoteEffectKey,
    ) -> RemoteResult<(&mut E::Process, &mut TerminalSlot)> {
        self.check_current_key(key)?;
        let (entry, journal) = self.entry(key)?;
        if entry.terminal.is_none() {
            return Err(RemoteError::Unsupported(
                "managed process has no terminal".into(),
            ));
        }
        entry.refresh()?;
        if !matches!(entry.state, Execution::Owned { .. }) {
            entry.flush(journal)?;
            return Err(RemoteError::ProcessChanged);
        }
        let Execution::Owned { child, .. } = &mut entry.state else {
            unreachable!("entry was checked for an owned child");
        };
        Ok((child, entry.terminal.as_mut().expect("verified terminal")))
    }

    fn entry(&mut self, key: &RemoteEffectKey) -> RemoteResult<(&mut Entry<E::Process>, &mut J)> {
        self.check_key(key)?;
        let entry = self
            .effects
            .get_mut(&key.effect_id)
            .ok_or(RemoteError::UnknownEffect)?;
        if entry.key != *key {
            return Err(RemoteError::IdentityConflict);
        }
        Ok((entry, &mut self.journal))
    }

    fn reserve(&mut self, entry: Entry<E::Process>) -> RemoteResult<()> {
        let key = entry.key;
        if self.effects.contains_key(&key.effect_id)
            || self.idempotency_keys.contains(&key.idempotency_key)
        {
            return Err(RemoteError::IdentityConflict);
        }
        if self.effects.len() >= self.config.max_records.get() {
            return Err(RemoteError::Capacity);
        }
        self.idempotency_keys.insert(key.idempotency_key);
        self.effects.insert(key.effect_id, entry);
        Ok(())
    }

    async fn start(
        &mut self,
        key: RemoteEffectKey,
        launch: ManagedLaunch,
        approval: Bytes,
        now_ms: u64,
    ) -> RemoteResult<ManagedStatus> {
        self.check_current_key(&key)?;
        let action_digest =
            start_action_digest(&key, &launch, approval.len()).map_err(remote_error)?;
        if self.effects.contains_key(&key.effect_id) {
            let (entry, journal) = self.entry(&key)?;
            if entry.action_digest != action_digest {
                return Err(RemoteError::IdentityConflict);
            }
            entry.refresh()?;
            return entry.flush(journal);
        }
        if self.effects.values().any(|entry| {
            entry.key.fencing_epoch < key.fencing_epoch
                && matches!(
                    entry.state.status(),
                    ManagedState::Running(_)
                        | ManagedState::Orphaned(_)
                        | ManagedState::Interrupted
                )
        }) {
            return Err(self.fenced());
        }
        self.authorization
            .authorize(&key, action_digest, &approval, now_ms)?;
        self.reserve(Entry {
            key,
            action_digest,
            mode: launch.mode,
            terminal: TerminalSlot::new(launch.mode),
            state: Execution::Observed(ManagedState::Interrupted),
            output: ProcessOutput::closed(self.config.output_capacity, OutputWatermarks::default()),
            published: None,
        })?;
        let (entry, journal) = self.entry(&key)?;
        // A lost reply, cancelled future, or crash while spawning must never
        // cause a second launch with the same key.
        entry.flush(journal)?;

        let output = ProcessOutput::open(self.config.output_capacity, launch.mode);
        let mut child = self
            .executor
            .spawn_managed(launch, output.clone())
            .await
            .map_err(remote_error)?;
        let process = child.identity();
        if !valid_process(process) {
            if child.terminate().is_ok() {
                self.confirm_interrupted_stopped(&key)?;
            }
            return Err(RemoteError::ProcessChanged);
        }
        let reaper = self.orphan_reaper;
        let (entry, journal) = self.entry(&key)?;
        entry.output = output;
        entry.state = Execution::Owned { process, child };
        match entry.flush(journal) {
            Ok(status) => Ok(status),
            Err(error) => {
                // There is no acknowledged running receipt if journaling
                // failed. Keep the handle if cleanup also fails.
                if entry.reap(process, reaper).is_ok() {
                    let _ = entry.flush(journal);
                }
                Err(error)
            }
        }
    }
}

impl<E: ManagedProcessExecutor, A, J> Drop for ManagedExecServer<E, A, J> {
    fn drop(&mut self) {
        for entry in self.effects.values() {
            entry.output.fence(self.config.fencing_epoch);
        }
    }
}

enum Execution<P> {
    Owned { process: ProcessIdentity, child: P },
    Observed(ManagedState),
}

impl<P> Execution<P> {
    fn status(&self) -> ManagedState {
        match self {
            Self::Owned { process, .. } => ManagedState::Running(*process),
            Self::Observed(status) => *status,
        }
    }
}

struct Entry<P> {
    key: RemoteEffectKey,
    action_digest: [u8; 32],
    mode: LaunchMode,
    terminal: Option<TerminalSlot>,
    state: Execution<P>,
    output: ProcessOutput,
    published: Option<ManagedStatus>,
}

struct TerminalSlot {
    size: PtySize,
    controller: Weak<()>,
}

impl TerminalSlot {
    fn new(mode: LaunchMode) -> Option<Self> {
        let LaunchMode::Pty(size) = mode else {
            return None;
        };
        Some(Self {
            size,
            controller: Weak::new(),
        })
    }
}

impl<P: ManagedProcess> Entry<P> {
    fn stop_owned(&mut self) -> RemoteResult<()> {
        self.refresh()?;
        let Execution::Owned { process, child } = &mut self.state else {
            return if matches!(self.state.status(), ManagedState::Exited { .. }) {
                Ok(())
            } else {
                Err(RemoteError::ProcessChanged)
            };
        };
        child.terminate().map_err(remote_error)?;
        let exit = child.wait().map_err(remote_error)?;
        self.output.finish_all();
        self.state = Execution::Observed(ManagedState::Exited {
            process: *process,
            exit,
        });
        Ok(())
    }

    fn flush(&mut self, journal: &mut impl ManagedExecJournal) -> RemoteResult<ManagedStatus> {
        let status = ManagedStatus {
            state: self.state.status(),
            output: self.output.watermarks(),
        };
        if self.published != Some(status) {
            journal
                .persist(&ManagedExecRecord {
                    key: self.key,
                    action_digest: self.action_digest,
                    mode: self.mode,
                    status,
                })
                .map_err(remote_error)?;
            self.published = Some(status);
        }
        Ok(status)
    }

    fn refresh(&mut self) -> RemoteResult<()> {
        let Execution::Owned { process, child } = &mut self.state else {
            return Ok(());
        };
        if child.identity() != *process {
            return Err(RemoteError::ProcessChanged);
        }
        if let Some(exit) = child.try_wait().map_err(remote_error)? {
            self.output.finish_all();
            self.state = Execution::Observed(ManagedState::Exited {
                process: *process,
                exit,
            });
        }
        Ok(())
    }

    fn reap(&mut self, process: ProcessIdentity, reaper: OrphanReaper) -> RemoteResult<()> {
        if self.state.status().process() != Some(process) {
            return Err(RemoteError::ProcessChanged);
        }
        self.refresh()?;
        match &mut self.state {
            Execution::Owned { child, .. } => child.terminate().map_err(remote_error)?,
            Execution::Observed(ManagedState::Orphaned(_)) => {
                reaper(process).map_err(remote_error)?
            }
            Execution::Observed(_) => {
                self.output.discard();
                return Ok(());
            }
        }
        self.state = Execution::Observed(ManagedState::Reaped(process));
        self.output.discard();
        Ok(())
    }
}

fn valid_process(process: ProcessIdentity) -> bool {
    process.pid > 1 && process.start_time != 0
}

#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
fn platform_reaper(process: ProcessIdentity) -> Result<()> {
    octoii_sandbox::reap_orphan(process)
}

#[cfg(not(all(feature = "local", any(target_os = "linux", target_os = "macos"))))]
fn platform_reaper(_process: ProcessIdentity) -> Result<()> {
    Err(SandboxError::Unsupported(
        "orphan reaping requires a local platform reaper",
    ))
}

pub(crate) fn remote_error(error: SandboxError) -> RemoteError {
    RemoteError::from(&error)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    use futures_executor::block_on;

    #[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
    use crate::frame::OutputStream;
    use crate::{
        client::{
            LocalExecClient, ManagedExecError, ManagedExecutor, ManagedResult, RemoteExecClient,
            RemoteExecTransport,
        },
        frame::managed_action_digest,
    };
    use octoii_sandbox::{CommandSpec, ProcessExit};

    use super::*;

    const SCOPE: [u8; 16] = [4; 16];
    const PROCESS: ProcessIdentity = ProcessIdentity {
        pid: 301,
        start_time: 401,
    };
    const KEY: RemoteEffectKey = RemoteEffectKey {
        scope_id: SCOPE,
        effect_id: [8; 16],
        idempotency_key: [11; 16],
        fencing_epoch: 3,
    };

    fn config() -> ManagedExecConfig {
        ManagedExecConfig {
            scope_id: SCOPE,
            fencing_epoch: KEY.fencing_epoch,
            max_records: NonZeroUsize::new(8).unwrap(),
            output_capacity: NonZeroUsize::new(64).unwrap(),
        }
    }

    fn quiet(state: ManagedState) -> ManagedStatus {
        ManagedStatus {
            state,
            output: OutputWatermarks::default(),
        }
    }

    fn session(epoch: u64) -> AuthenticatedExecSession {
        AuthenticatedExecSession {
            scope_id: SCOPE,
            fencing_epoch: epoch,
        }
    }

    fn command() -> CommandSpec {
        CommandSpec {
            program: "/bin/sleep".into(),
            args: vec!["30".into()],
            env: BTreeMap::new(),
            cwd: None,
        }
    }

    fn launch() -> ManagedLaunch {
        ManagedLaunch::pipes(command())
    }

    struct ExplicitAuthorization;

    impl StartAuthorization for ExplicitAuthorization {
        fn authorize(
            &mut self,
            _key: &RemoteEffectKey,
            _action_digest: [u8; 32],
            encoded_approval: &[u8],
            _trusted_now_ms: u64,
        ) -> RemoteResult<()> {
            if encoded_approval == b"test-only approval" {
                Ok(())
            } else {
                Err(RemoteError::Unauthorized)
            }
        }
    }

    #[derive(Default)]
    struct Calls {
        spawn: Cell<usize>,
        terminate: Cell<usize>,
        exit: Cell<Option<ProcessExit>>,
    }

    struct FakeExecutor(Rc<Calls>);
    struct FakeProcess(Rc<Calls>);

    impl ChildProcess for FakeProcess {
        fn identity(&self) -> ProcessIdentity {
            PROCESS
        }

        fn try_wait(&mut self) -> Result<Option<ProcessExit>> {
            Ok(self.0.exit.get())
        }

        fn wait(&mut self) -> Result<ProcessExit> {
            unreachable!("managed polling must not wait")
        }

        fn terminate(&mut self) -> Result<()> {
            self.0.terminate.set(self.0.terminate.get() + 1);
            Ok(())
        }
    }

    impl ManagedProcess for FakeProcess {}

    impl ManagedProcessExecutor for FakeExecutor {
        type Process = FakeProcess;

        async fn spawn_managed(
            &self,
            _launch: ManagedLaunch,
            _output: ProcessOutput,
        ) -> Result<FakeProcess> {
            self.0.spawn.set(self.0.spawn.get() + 1);
            Ok(FakeProcess(Rc::clone(&self.0)))
        }
    }

    enum NextReply {
        Deliver,
        Lose,
    }

    struct Loopback<'a, E: ManagedProcessExecutor, A, J> {
        server: &'a mut ManagedExecServer<E, A, J>,
        connection: RemoteExecConnection,
        next_reply: NextReply,
    }

    impl<E, A, J> RemoteExecTransport for Loopback<'_, E, A, J>
    where
        E: ManagedProcessExecutor,
        A: StartAuthorization,
        J: ManagedExecJournal,
    {
        async fn exchange(&mut self, request: Bytes) -> Result<Bytes> {
            let reply = self
                .server
                .receive(&mut self.connection, request, 20)
                .await?;
            if matches!(
                std::mem::replace(&mut self.next_reply, NextReply::Deliver),
                NextReply::Lose
            ) {
                return Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into());
            }
            Ok(reply)
        }

        fn poll_output(&mut self, cx: &mut Context<'_>) -> Poll<Result<Bytes>> {
            self.connection.poll_output(cx).map(|frame| frame.encode())
        }
    }

    fn client<E, A, J>(
        server: &mut ManagedExecServer<E, A, J>,
        epoch: u64,
    ) -> RemoteExecClient<Loopback<'_, E, A, J>>
    where
        E: ManagedProcessExecutor,
        A: StartAuthorization,
        J: ManagedExecJournal,
    {
        RemoteExecClient::new(Loopback {
            server,
            connection: RemoteExecConnection::new(session(epoch)),
            next_reply: NextReply::Deliver,
        })
    }

    fn assert_remote<T>(actual: ManagedResult<T>, expected: RemoteError) {
        assert!(matches!(actual, Err(ManagedExecError::Remote(error)) if error == expected));
    }

    #[test]
    fn lost_start_reply_attaches_once_and_fences_the_old_connection() {
        block_on(async {
            let calls = Rc::new(Calls::default());
            let mut server = ManagedExecServer::new(
                config(),
                FakeExecutor(Rc::clone(&calls)),
                ExplicitAuthorization,
                VolatileExecJournal,
            );
            assert_remote(
                client(&mut server, KEY.fencing_epoch).attach(KEY).await,
                RemoteError::UnknownEffect,
            );
            {
                let mut client = RemoteExecClient::new(Loopback {
                    server: &mut server,
                    connection: RemoteExecConnection::new(session(KEY.fencing_epoch)),
                    next_reply: NextReply::Lose,
                });
                assert!(matches!(
                    client
                        .start(KEY, launch(), Bytes::from_static(b"test-only approval"))
                        .await,
                    Err(ManagedExecError::CodecOrTransport(SandboxError::Io(_)))
                ));
                assert_eq!(calls.spawn.get(), 1);
            }
            {
                let mut client = client(&mut server, KEY.fencing_epoch);
                assert_eq!(
                    client.attach(KEY).await.unwrap(),
                    quiet(ManagedState::Running(PROCESS))
                );
                assert_eq!(
                    client.start(KEY, launch(), Bytes::new()).await.unwrap(),
                    quiet(ManagedState::Running(PROCESS))
                );
                let mut different = launch();
                different.command.args.push("changed".into());
                assert_remote(
                    client.start(KEY, different, Bytes::new()).await,
                    RemoteError::IdentityConflict,
                );
                assert_remote(
                    client
                        .reap(
                            KEY,
                            ProcessIdentity {
                                start_time: PROCESS.start_time + 1,
                                ..PROCESS
                            },
                        )
                        .await,
                    RemoteError::ProcessChanged,
                );
                assert_eq!(calls.terminate.get(), 0);
            }
            let epoch = KEY.fencing_epoch + 1;
            assert_eq!(server.advance_epoch(epoch), Ok(1));
            assert_remote(
                client(&mut server, KEY.fencing_epoch).poll(KEY).await,
                RemoteError::Fenced {
                    current_epoch: epoch,
                },
            );
            let mut replacement = client(&mut server, epoch);
            assert_eq!(
                replacement.attach(KEY).await.unwrap(),
                quiet(ManagedState::Reaped(PROCESS))
            );
            assert_eq!(
                replacement.reap(KEY, PROCESS).await.unwrap(),
                quiet(ManagedState::Reaped(PROCESS))
            );
            assert_remote(
                replacement
                    .start(
                        RemoteEffectKey {
                            fencing_epoch: epoch,
                            ..KEY
                        },
                        launch(),
                        Bytes::from_static(b"test-only approval"),
                    )
                    .await,
                RemoteError::IdentityConflict,
            );
            assert_eq!(calls.spawn.get(), 1);
            assert_eq!(calls.terminate.get(), 1);
        });
    }

    #[test]
    fn unauthorized_managed_start_never_dispatches() {
        block_on(async {
            let calls = Rc::new(Calls::default());
            let mut server = ManagedExecServer::new(
                config(),
                FakeExecutor(Rc::clone(&calls)),
                ExplicitAuthorization,
                VolatileExecJournal,
            );
            {
                let mut current = client(&mut server, KEY.fencing_epoch);
                assert_remote(
                    current.start(KEY, launch(), Bytes::new()).await,
                    RemoteError::Unauthorized,
                );
                let other = RemoteEffectKey {
                    scope_id: [99; 16],
                    ..KEY
                };
                assert_remote(current.attach(other).await, RemoteError::Unauthorized);
            }
            let mut forged_epoch = client(&mut server, KEY.fencing_epoch + 1);
            assert_remote(
                forged_epoch
                    .start(KEY, launch(), Bytes::from_static(b"test-only approval"))
                    .await,
                RemoteError::Fenced {
                    current_epoch: KEY.fencing_epoch,
                },
            );
            assert_eq!(calls.spawn.get(), 0);
        });
    }

    #[test]
    fn managed_sessions_share_pty_input_validation() {
        block_on(async {
            let mut server = ManagedExecServer::new(
                config(),
                FakeExecutor(Rc::new(Calls::default())),
                ExplicitAuthorization,
                VolatileExecJournal,
            );
            let data = Bytes::from(vec![0; crate::frame::MAX_STDIN_CHUNK_BYTES as usize + 1]);
            let size = PtySize { rows: 0, cols: 80 };
            {
                let mut local =
                    LocalExecClient::new(&mut server, session(KEY.fencing_epoch), || 20);
                assert_remote(
                    local.write_stdin(KEY, data.clone()).await,
                    RemoteError::Overflow,
                );
                assert!(matches!(
                    local.resize(KEY, size).await,
                    Err(ManagedExecError::Remote(RemoteError::Invalid(_)))
                ));
            }
            let mut remote = client(&mut server, KEY.fencing_epoch);
            assert_remote(remote.write_stdin(KEY, data).await, RemoteError::Overflow);
            assert!(matches!(
                remote.resize(KEY, size).await,
                Err(ManagedExecError::Remote(RemoteError::Invalid(_)))
            ));
        });
    }

    #[test]
    fn polling_and_reaping_keep_the_first_terminal_result() {
        block_on(async {
            let calls = Rc::new(Calls::default());
            let mut server = ManagedExecServer::new(
                config(),
                FakeExecutor(Rc::clone(&calls)),
                ExplicitAuthorization,
                VolatileExecJournal,
            );
            let mut current = client(&mut server, KEY.fencing_epoch);
            let approval = Bytes::from_static(b"test-only approval");
            assert_eq!(
                current.start(KEY, launch(), approval).await.unwrap(),
                quiet(ManagedState::Running(PROCESS))
            );
            let exit = ProcessExit {
                code: Some(42),
                signal: None,
            };
            calls.exit.set(Some(exit));
            let status = quiet(ManagedState::Exited {
                process: PROCESS,
                exit,
            });
            assert_eq!(current.poll(KEY).await.unwrap(), status);
            assert_eq!(current.reap(KEY, PROCESS).await.unwrap(), status);
            assert_eq!(
                current.start(KEY, launch(), Bytes::new()).await.unwrap(),
                status
            );
            assert_eq!(calls.spawn.get(), 1);
            assert_eq!(calls.terminate.get(), 0);
        });
    }

    #[test]
    fn missing_process_identity_fences_handoff_until_host_confirms_cleanup() {
        block_on(async {
            let calls = Rc::new(Calls::default());
            let record = ManagedExecRecord {
                key: KEY,
                action_digest: managed_action_digest(&KEY, &launch()).unwrap(),
                mode: LaunchMode::Pipes,
                status: quiet(ManagedState::Interrupted),
            };
            let mut server = ManagedExecServer::restore(
                config(),
                FakeExecutor(Rc::clone(&calls)),
                ExplicitAuthorization,
                VolatileExecJournal,
                [record],
            )
            .unwrap();
            let epoch = KEY.fencing_epoch + 1;
            let next = RemoteEffectKey {
                fencing_epoch: epoch,
                effect_id: [49; 16],
                idempotency_key: [50; 16],
                ..KEY
            };
            assert_eq!(
                server.advance_epoch(epoch),
                Err(RemoteError::Fenced {
                    current_epoch: epoch
                })
            );
            assert_remote(
                client(&mut server, epoch)
                    .start(next, launch(), Bytes::from_static(b"test-only approval"))
                    .await,
                RemoteError::Fenced {
                    current_epoch: epoch,
                },
            );
            assert_eq!(calls.spawn.get(), 0);
            server.confirm_interrupted_stopped(&KEY).unwrap();
            server.confirm_interrupted_stopped(&KEY).unwrap();
            assert_eq!(server.advance_epoch(epoch), Ok(0));
            assert_eq!(
                client(&mut server, epoch)
                    .start(next, launch(), Bytes::from_static(b"test-only approval"))
                    .await
                    .unwrap(),
                quiet(ManagedState::Running(PROCESS))
            );
        });
    }

    #[test]
    fn trusted_restore_checks_orphan_identity_and_keeps_terminal_receipts() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static REAPS: AtomicUsize = AtomicUsize::new(0);
        fn reap_known(process: ProcessIdentity) -> Result<()> {
            assert_eq!(process, PROCESS);
            if REAPS.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(std::io::Error::other("test cleanup was postponed").into());
            }
            Ok(())
        }

        block_on(async {
            let calls = Rc::new(Calls::default());
            let record = ManagedExecRecord {
                key: KEY,
                action_digest: managed_action_digest(&KEY, &launch()).unwrap(),
                mode: LaunchMode::Pipes,
                status: quiet(ManagedState::Running(PROCESS)),
            };
            let mut server = ManagedExecServer::restore(
                config(),
                FakeExecutor(Rc::clone(&calls)),
                ExplicitAuthorization,
                VolatileExecJournal,
                [record],
            )
            .unwrap()
            .with_orphan_reaper(reap_known);
            {
                let mut current = client(&mut server, KEY.fencing_epoch);
                assert_eq!(
                    current.attach(KEY).await.unwrap(),
                    quiet(ManagedState::Orphaned(PROCESS))
                );
                assert_remote(
                    current
                        .reap(
                            KEY,
                            ProcessIdentity {
                                pid: PROCESS.pid + 1,
                                ..PROCESS
                            },
                        )
                        .await,
                    RemoteError::ProcessChanged,
                );
                assert_eq!(REAPS.load(Ordering::Relaxed), 0);
            }
            let epoch = KEY.fencing_epoch + 1;
            assert!(matches!(
                server.advance_epoch(epoch),
                Err(RemoteError::Io { .. })
            ));
            assert_remote(
                client(&mut server, epoch)
                    .start(
                        RemoteEffectKey {
                            effect_id: [41; 16],
                            idempotency_key: [42; 16],
                            fencing_epoch: epoch,
                            ..KEY
                        },
                        launch(),
                        Bytes::from_static(b"test-only approval"),
                    )
                    .await,
                RemoteError::Fenced {
                    current_epoch: epoch,
                },
            );
            assert_eq!(server.advance_epoch(epoch), Ok(1));
            assert_eq!(server.advance_epoch(epoch), Ok(0));
            assert_eq!(
                client(&mut server, epoch).reap(KEY, PROCESS).await.unwrap(),
                quiet(ManagedState::Reaped(PROCESS))
            );
            assert_eq!(REAPS.load(Ordering::Relaxed), 2);
            assert_eq!(calls.spawn.get(), 0);
        });
    }

    struct FailingRunningJournal;

    impl ManagedExecJournal for FailingRunningJournal {
        fn persist(&mut self, record: &ManagedExecRecord) -> Result<()> {
            if matches!(record.status.state, ManagedState::Running(_)) {
                return Err(
                    std::io::Error::other("test failure persisting running identity").into(),
                );
            }
            Ok(())
        }
    }

    #[test]
    fn running_journal_failure_terminates_without_acknowledging_or_restarting() {
        block_on(async {
            let calls = Rc::new(Calls::default());
            let mut server = ManagedExecServer::new(
                ManagedExecConfig {
                    max_records: NonZeroUsize::new(1).unwrap(),
                    ..config()
                },
                FakeExecutor(Rc::clone(&calls)),
                ExplicitAuthorization,
                FailingRunningJournal,
            );
            let mut client = client(&mut server, KEY.fencing_epoch);
            let approval = Bytes::from_static(b"test-only approval");
            assert!(matches!(
                client.start(KEY, launch(), approval.clone()).await,
                Err(ManagedExecError::Remote(RemoteError::Io { .. }))
            ));
            assert_eq!(
                client.attach(KEY).await.unwrap(),
                quiet(ManagedState::Reaped(PROCESS))
            );
            assert_remote(
                client
                    .start(
                        RemoteEffectKey {
                            effect_id: [12; 16],
                            idempotency_key: [13; 16],
                            ..KEY
                        },
                        launch(),
                        approval,
                    )
                    .await,
                RemoteError::Capacity,
            );
            assert_eq!(calls.spawn.get(), 1);
            assert_eq!(calls.terminate.get(), 1);
        });
    }

    #[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn signed_wire_start_reconnects_and_fences_a_real_local_process() {
        use ed25519_dalek::SigningKey;
        use octoii_e2ee::{DeviceId, ScopeId, SignedApproval};

        block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let paths = octoii_sandbox::PathPolicy::new([root.clone()]).unwrap();
            let executor = crate::local::LocalManagedExecutor::new(
                paths,
                octoii_sandbox::PlatformSandbox::None,
            );
            let human = SigningKey::from_bytes(&[0x27; 32]);
            let writer = DeviceId::from_ed25519_key(&human.verifying_key());
            let mut launch = launch();
            launch.command.cwd = Some(root);
            let mut approval = SignedApproval {
                version: SignedApproval::VERSION,
                scope_id: ScopeId(SCOPE),
                epoch: KEY.fencing_epoch,
                effect_id: KEY.effect_id,
                action_digest: managed_action_digest(&KEY, &launch).unwrap(),
                expires_at: 21,
                writer,
                signature: [0; 64],
            };
            approval.sign(&human).unwrap();
            let proof = Bytes::from(approval.encode().unwrap());
            let mut server = ManagedExecServer::new(
                config(),
                executor,
                crate::approval::ApprovalGate::new(ScopeId(SCOPE), writer),
                VolatileExecJournal,
            );
            let process = {
                let mut client = client(&mut server, KEY.fencing_epoch);
                let mut tampered = launch.clone();
                tampered.command.args[0] = "31".into();
                assert_remote(
                    client.start(KEY, tampered, proof.clone()).await,
                    RemoteError::Unauthorized,
                );
                let ManagedState::Running(process) =
                    client.start(KEY, launch, proof).await.unwrap().state
                else {
                    panic!("approved child did not start");
                };
                process
            };
            assert_eq!(
                client(&mut server, KEY.fencing_epoch)
                    .attach(KEY)
                    .await
                    .unwrap(),
                quiet(ManagedState::Running(process))
            );
            let epoch = KEY.fencing_epoch + 1;
            assert_eq!(server.advance_epoch(epoch), Ok(1));
            let mut replacement = client(&mut server, epoch);
            assert_eq!(
                replacement.poll(KEY).await.unwrap(),
                quiet(ManagedState::Reaped(process))
            );
            assert_eq!(
                replacement.reap(KEY, process).await.unwrap(),
                quiet(ManagedState::Reaped(process))
            );
        });
    }

    #[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn local_and_remote_sessions_share_managed_terminal_lifecycle() {
        use std::task::{Wake, Waker};
        use std::thread;
        use std::time::{Duration, Instant};

        use ed25519_dalek::SigningKey;
        use octoii_e2ee::{DeviceId, ScopeId, SignedApproval};

        struct WakeThread(thread::Thread);
        impl Wake for WakeThread {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        fn next_output(exec: &mut impl ManagedExecutor) -> ManagedOutput {
            let waker = Waker::from(Arc::new(WakeThread(thread::current())));
            let mut cx = Context::from_waker(&waker);
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                if let Poll::Ready(output) = exec.poll_output(&mut cx) {
                    return output.unwrap();
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "terminal did not wake the output subscription"
                );
                thread::park_timeout(remaining);
            }
        }

        block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let paths = octoii_sandbox::PathPolicy::new([cwd.clone()]).unwrap();
            let executor = crate::local::LocalManagedExecutor::new(
                paths,
                octoii_sandbox::PlatformSandbox::None,
            );
            let approver = SigningKey::from_bytes(&[0x31; 32]);
            let writer = DeviceId::from_ed25519_key(&approver.verifying_key());
            let launch = ManagedLaunch::pty(CommandSpec {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "/bin/stty -echo; printf ready; IFS= read -r line; printf 'got:%s size:%s' \"$line\" \"$(/bin/stty size)\"".into(),
                ],
                env: BTreeMap::new(),
                cwd: Some(cwd),
            }, PtySize { rows: 20, cols: 60 });
            let mut approval = SignedApproval {
                version: SignedApproval::VERSION,
                scope_id: ScopeId(SCOPE),
                epoch: KEY.fencing_epoch,
                effect_id: KEY.effect_id,
                action_digest: managed_action_digest(&KEY, &launch).unwrap(),
                expires_at: 21,
                writer,
                signature: [0; 64],
            };
            approval.sign(&approver).unwrap();
            let proof = Bytes::from(approval.encode().unwrap());
            let mut server = ManagedExecServer::new(
                config(),
                executor,
                crate::approval::ApprovalGate::new(ScopeId(SCOPE), writer),
                VolatileExecJournal,
            );

            let process = {
                let mut local =
                    LocalExecClient::new(&mut server, session(KEY.fencing_epoch), || 20);
                let mut different_size = launch.clone();
                different_size.mode = LaunchMode::Pty(PtySize { rows: 20, cols: 61 });
                assert_remote(
                    local.start(KEY, different_size, proof.clone()).await,
                    RemoteError::Unauthorized,
                );
                assert_remote(
                    local
                        .start(
                            KEY,
                            ManagedLaunch::pipes(launch.command.clone()),
                            proof.clone(),
                        )
                        .await,
                    RemoteError::Unauthorized,
                );
                let ManagedState::Running(process) =
                    local.start(KEY, launch, proof).await.unwrap().state
                else {
                    panic!("expected an approved live terminal");
                };
                local
                    .subscribe_output(KEY, OutputStream::Terminal, 0, 7, 5)
                    .await
                    .unwrap();
                let mut ready = Vec::new();
                while ready.len() < 5 {
                    let ManagedOutput {
                        subscription: 7,
                        event: RemoteOutputEvent::Chunk(chunk),
                    } = next_output(&mut local)
                    else {
                        panic!("expected a terminal chunk");
                    };
                    assert_eq!(chunk.stream, OutputStream::Terminal);
                    ready.extend_from_slice(&chunk.data);
                }
                assert_eq!(ready, b"ready");
                process
            };

            let original_size = PtySize { rows: 20, cols: 60 };
            let mut controller = RemoteExecConnection::new(session(KEY.fencing_epoch));
            let claim = server
                .handle(
                    &mut controller,
                    RemoteFrame::Request {
                        id: 1,
                        request: RemoteRequest::AttachTerminal {
                            key: KEY,
                            control: true,
                        },
                    },
                    20,
                )
                .await
                .unwrap();
            assert_eq!(
                claim,
                RemoteFrame::Response {
                    id: 1,
                    response: RemoteResponse::TerminalAttached(original_size),
                }
            );
            let mut remote = client(&mut server, KEY.fencing_epoch);
            let attached = remote.attach(KEY).await.unwrap();
            assert_eq!(attached.state, ManagedState::Running(process));
            assert_eq!(attached.output.terminal_bytes, 5);
            assert_eq!(attached.output.stdout_bytes, 0);
            assert_eq!(attached.output.stderr_bytes, 0);
            assert_eq!(
                remote.attach_terminal(KEY, false).await.unwrap(),
                original_size
            );
            assert_remote(
                remote
                    .write_stdin(KEY, Bytes::from_static(b"not-owner\n"))
                    .await,
                RemoteError::Unauthorized,
            );
            assert_remote(
                remote.resize(KEY, original_size).await,
                RemoteError::Unauthorized,
            );
            assert_remote(
                remote.attach_terminal(KEY, true).await,
                RemoteError::IdentityConflict,
            );
            drop(controller);
            assert_eq!(
                remote.attach_terminal(KEY, true).await.unwrap(),
                original_size
            );
            remote.release_terminal(KEY).await.unwrap();
            assert_remote(
                remote.resize(KEY, original_size).await,
                RemoteError::Unauthorized,
            );
            assert_eq!(
                remote.attach_terminal(KEY, true).await.unwrap(),
                original_size
            );
            remote
                .resize(
                    KEY,
                    PtySize {
                        rows: 42,
                        cols: 100,
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                remote
                    .write_stdin(KEY, Bytes::from_static(b"ping\n"))
                    .await
                    .unwrap(),
                5
            );

            let deadline = Instant::now() + Duration::from_secs(8);
            let exited = loop {
                let status = remote.poll(KEY).await.unwrap();
                if matches!(status.state, ManagedState::Exited { .. }) {
                    break status;
                }
                assert!(Instant::now() < deadline, "managed terminal did not exit");
                thread::sleep(Duration::from_millis(2));
            };
            let tail = remote
                .read_output(KEY, OutputStream::Terminal, 5, 64)
                .await
                .unwrap();
            assert!(tail.eof);
            assert_eq!(tail.data, b"got:ping size:42 100"[..]);
            assert_eq!(remote.reap(KEY, process).await.unwrap(), exited);
            drop(remote);

            let epoch = KEY.fencing_epoch + 1;
            server.advance_epoch(epoch).unwrap();
            let mut stale = client(&mut server, KEY.fencing_epoch);
            assert_remote(
                stale.write_stdin(KEY, Bytes::from_static(b"late")).await,
                RemoteError::Fenced {
                    current_epoch: epoch,
                },
            );
            assert_remote(
                stale.resize(KEY, PtySize { rows: 20, cols: 60 }).await,
                RemoteError::Fenced {
                    current_epoch: epoch,
                },
            );
        });
    }

    #[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn signed_live_pipes_push_on_readiness_and_resume_a_bounded_final_tail() {
        use std::sync::Arc;
        use std::task::{Wake, Waker};
        use std::thread;
        use std::time::{Duration, Instant};

        use ed25519_dalek::SigningKey;
        use octoii_e2ee::{DeviceId, ScopeId, SignedApproval};

        struct WakeThread(thread::Thread);
        impl Wake for WakeThread {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        fn next_push(connection: &mut RemoteExecConnection) -> RemoteFrame {
            let waker = Waker::from(Arc::new(WakeThread(thread::current())));
            let mut context = Context::from_waker(&waker);
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                if let Poll::Ready(frame) = connection.poll_output(&mut context) {
                    return RemoteFrame::decode(frame.encode().unwrap()).unwrap();
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "pipe drainer did not wake the stream");
                thread::park_timeout(remaining);
            }
        }

        fn assert_push(frame: RemoteFrame, id: u64, data: &[u8]) {
            let RemoteFrame::Push {
                subscription,
                event: RemoteOutputEvent::Chunk(chunk),
            } = frame
            else {
                panic!("expected one output push");
            };
            assert_eq!(subscription, id);
            assert_eq!(chunk.stream, OutputStream::Stdout);
            assert_eq!(chunk.data, data);
            assert!(!chunk.eof);
        }

        block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let paths = octoii_sandbox::PathPolicy::new([root.clone()]).unwrap();
            let executor = crate::local::LocalManagedExecutor::new(
                paths,
                octoii_sandbox::PlatformSandbox::None,
            );
            let human = SigningKey::from_bytes(&[0x45; 32]);
            let writer = DeviceId::from_ed25519_key(&human.verifying_key());
            let launch = ManagedLaunch::pipes(CommandSpec {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    concat!(
                        "printf hello; printf E >&2; ",
                        "while [ ! -f go ]; do /bin/sleep 0.01; done; ",
                        "/usr/bin/head -c 131072 /dev/zero; printf final; ",
                        "/usr/bin/head -c 98304 /dev/zero >&2; printf tail >&2",
                    )
                    .into(),
                ],
                env: BTreeMap::new(),
                cwd: Some(root.clone()),
            });
            let mut approval = SignedApproval {
                version: SignedApproval::VERSION,
                scope_id: ScopeId(SCOPE),
                epoch: KEY.fencing_epoch,
                effect_id: KEY.effect_id,
                action_digest: managed_action_digest(&KEY, &launch).unwrap(),
                expires_at: 21,
                writer,
                signature: [0; 64],
            };
            approval.sign(&human).unwrap();
            let mut server = ManagedExecServer::new(
                config(),
                executor,
                crate::approval::ApprovalGate::new(ScopeId(SCOPE), writer),
                VolatileExecJournal,
            );
            let mut current = client(&mut server, KEY.fencing_epoch);
            let running = current
                .start(KEY, launch, Bytes::from(approval.encode().unwrap()))
                .await
                .unwrap();
            let ManagedState::Running(process) = running.state else {
                panic!("expected process to wait at the test barrier");
            };
            const ID: u64 = 7;
            current
                .subscribe_output(KEY, OutputStream::Stdout, 0, ID, 3)
                .await
                .unwrap();
            assert_push(
                next_push(&mut current.transport_mut().connection),
                ID,
                b"hel",
            );
            let mut noop = Context::from_waker(Waker::noop());
            assert!(
                current
                    .transport_mut()
                    .connection
                    .poll_output(&mut noop)
                    .is_pending()
            );
            current.grant_output(ID, 5).await.unwrap();
            current.grant_output(ID, 5).await.unwrap();
            assert_push(
                next_push(&mut current.transport_mut().connection),
                ID,
                b"lo",
            );
            std::fs::write(root.join("go"), b"").unwrap();

            let deadline = Instant::now() + Duration::from_secs(8);
            let exited = loop {
                let status = current.poll(KEY).await.unwrap();
                if matches!(status.state, ManagedState::Exited { .. }) {
                    break status;
                }
                assert!(Instant::now() < deadline, "pipe output blocked the process");
                thread::sleep(Duration::from_millis(2));
            };
            const STDOUT: u64 = 5 + 131072 + 5;
            const STDERR: u64 = 1 + 98304 + 4;
            assert_eq!(
                exited.output,
                OutputWatermarks {
                    stdout_bytes: STDOUT,
                    stderr_bytes: STDERR,
                    terminal_bytes: 0,
                }
            );

            drop(current);
            let mut reconnected = client(&mut server, KEY.fencing_epoch);
            assert_eq!(reconnected.attach(KEY).await.unwrap(), exited);
            let prefix = reconnected
                .read_output(KEY, OutputStream::Stdout, 0, 7)
                .await
                .unwrap();
            assert_eq!(
                (prefix.base_offset, prefix.offset),
                (STDOUT - 64, STDOUT - 64)
            );
            assert_eq!(prefix.data.as_ref(), &[0; 7]);
            assert!(!prefix.eof);
            let suffix = reconnected
                .read_output(KEY, OutputStream::Stdout, prefix.next_offset, 512)
                .await
                .unwrap();
            assert_eq!((suffix.next_offset, suffix.total_bytes), (STDOUT, STDOUT));
            assert_eq!(suffix.data.as_ref(), [&[0; 52][..], &b"final"[..]].concat());
            assert!(suffix.eof);
            let stderr = reconnected
                .read_output(KEY, OutputStream::Stderr, 0, 64)
                .await
                .unwrap();
            assert_eq!(stderr.offset, STDERR - 64);
            assert_eq!(stderr.data.as_ref(), [&[0; 60][..], &b"tail"[..]].concat());
            assert!(stderr.eof);

            assert_eq!(reconnected.reap(KEY, process).await.unwrap(), exited);
            let discarded = reconnected
                .read_output(KEY, OutputStream::Stdout, 0, 64)
                .await
                .unwrap();
            assert_eq!(
                (discarded.base_offset, discarded.next_offset),
                (STDOUT, STDOUT)
            );
            assert!(discarded.eof && discarded.data.is_empty());

            reconnected
                .subscribe_output(KEY, OutputStream::Stdout, STDOUT, ID, 0)
                .await
                .unwrap();
            let Loopback {
                server,
                mut connection,
                ..
            } = reconnected.into_transport();
            let epoch = KEY.fencing_epoch + 1;
            server.advance_epoch(epoch).unwrap();
            assert_eq!(
                next_push(&mut connection),
                RemoteFrame::Push {
                    subscription: ID,
                    event: RemoteOutputEvent::Error(RemoteError::Fenced {
                        current_epoch: epoch
                    }),
                }
            );
            assert!(matches!(
                client(server, epoch)
                    .read_output(KEY, OutputStream::Stdout, STDOUT, 64)
                    .await,
                Err(ManagedExecError::Remote(RemoteError::Fenced { current_epoch })) if current_epoch == epoch
            ));
        });
    }
}
