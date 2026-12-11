//! Ring 0 microkernel runtime services embedded inside `octoii-daemon`:
//! - Per-Proc `PtyOscSession` (`octoii-osc` 4-bucket filter + `OSC 7900/7901` trackers)
//! - Per-Proc `FrameBatcher` (`octoii-stream` Mode 2026 / 8ms coalescing + LZ4 encoding)
//! - Per-Proc `SizeOwnerQueue` (decoupled PTY resize arbitration)
//! - Global `WaitGraph` (`EDEADLK` cycle detection with RAII `WaitLease`)
//! - Global `RevocationTable` (O(1) instant grant/actor revocation)
//! - Native Unix `proc.pause` / `proc.resume` and host pressure probe
//! - Loopback `vault.proxy` server bridge (`octoii-vault-proxy`)

pub mod event_bus;
pub mod osc_pipe;
pub mod pressure;
pub mod proc_tokens;
pub mod process_control;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, RwLock};

use octoii_core::{
    ActorId, Caps, GrantClaims, GrantId, KernelError, NodeId, PressureAction, PressureLevel,
    PressureResource, ProcId, ProcResourceUsage, PtySize, RevocationTable, SessionId, SignedGrant,
    SizeClaimMode, SizeOwnerQueue, SizeOwnerSnapshot, TerminalAttachmentId, WaitGraph,
    decide_pressure_action, verify_grant_chain,
};
use octoii_stream::batcher::FrameBatcher;
use octoii_stream::codec::{EncodedFrame, encode_payload};
use octoii_vault_proxy::ProxyError;
use octoii_vault_proxy::policy::SecretBinding;
use octoii_vault_proxy::redact::StreamingRedactor;
use octoii_vault_proxy::server::{
    HyperHttpForwarder, SecretVault, SystemHostResolver, VaultProxyServer,
};
use tokio::sync::broadcast;
use zeroize::Zeroizing;

/// Real-time notification emitted whenever a capability grant or actor is revoked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevocationNotice {
    Grant(GrantId),
    Actor(ActorId),
}

pub use self::event_bus::{EventBus, SubscribedEventStream};
use self::osc_pipe::{ProcessedPtyChunk, PtyOscSession};
pub use self::proc_tokens::{ProcPrincipal, ProcTokenRegistry, ProcTokenState};

/// RAII lease removing `waiter` from the Ring 0 `WaitGraph` when a wait settles or cancels.
pub struct WaitLease {
    graph: Arc<Mutex<WaitGraph>>,
    waiter: ProcId,
}

impl Drop for WaitLease {
    fn drop(&mut self) {
        if let Ok(mut g) = self.graph.lock() {
            g.clear_waiter(self.waiter);
        }
    }
}

type VaultEntries = HashMap<(String, String), (SecretBinding, Zeroizing<String>)>;

/// Thread-safe secret store feeding `octoii-vault-proxy`.
#[derive(Default)]
pub struct DaemonSecretVault {
    entries: RwLock<VaultEntries>,
}

impl DaemonSecretVault {
    pub fn insert(
        &self,
        caller_token: impl Into<String>,
        binding: SecretBinding,
        secret: Zeroizing<String>,
    ) {
        let key = (caller_token.into(), binding.secret_ref.clone());
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(key, (binding, secret));
        }
    }

    pub fn revoke_caller(&self, caller_token: &str) {
        if let Ok(mut guard) = self.entries.write() {
            guard.retain(|(tok, _), _| tok != caller_token);
        }
    }

    /// Resolves a stored secret by `secret_ref` for kernel spawn-boundary injection (`proc.spawn(secret_refs)`).
    pub fn lookup_secret_value(&self, secret_ref: &str) -> Option<Zeroizing<String>> {
        let guard = self.entries.read().ok()?;
        guard
            .iter()
            .find(|((_, r), _)| r == secret_ref)
            .map(|(_, (_, secret))| Zeroizing::new(secret.as_str().to_string()))
    }
}

impl SecretVault for DaemonSecretVault {
    fn resolve(
        &self,
        caller_token: &str,
        secret_ref: &str,
    ) -> Result<(SecretBinding, Zeroizing<String>), ProxyError> {
        let guard = self
            .entries
            .read()
            .map_err(|_| ProxyError::Unauthorized)?;
        let (binding, secret) = guard
            .get(&(caller_token.to_string(), secret_ref.to_string()))
            .ok_or_else(|| ProxyError::SecretNotFound(secret_ref.to_string()))?;
        Ok((binding.clone(), Zeroizing::new(secret.as_str().to_string())))
    }
}

/// Shared per-PTY 4-bucket OSC filter (`octoii-osc`), streaming secret/token redactor,
/// and adaptive frame batcher (`octoii-stream`).
pub struct PtyPipeline {
    osc: PtyOscSession,
    redactor: StreamingRedactor,
    batcher: FrameBatcher,
}

impl PtyPipeline {
    pub fn feed(&mut self, raw: &[u8], now_ms: u64) -> (ProcessedPtyChunk, Option<EncodedFrame>) {
        let mut processed = self.osc.feed(raw);
        if !processed.clean_output.is_empty() {
            processed.clean_output = self.redactor.push_chunk(&processed.clean_output);
        }
        let batched = self
            .batcher
            .push(&processed.clean_output, self.osc.sync_output(), now_ms)
            .map(|bytes| encode_payload(&bytes));
        (processed, batched)
    }

    pub fn poll_flush(&mut self, now_ms: u64) -> Option<EncodedFrame> {
        self.batcher
            .poll_flush(now_ms)
            .map(|bytes| encode_payload(&bytes))
    }

    pub fn flush_now(&mut self, now_ms: u64) -> Option<EncodedFrame> {
        let tail = self.redactor.flush();
        if !tail.is_empty() {
            let _ = self.batcher.push(&tail, false, now_ms);
        }
        self.batcher
            .flush_now(now_ms)
            .map(|bytes| encode_payload(&bytes))
    }

    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.batcher.next_deadline_ms()
    }

    pub fn in_alt_screen(&self) -> bool {
        self.osc.in_alt_screen()
    }

    pub fn bracketed_paste(&self) -> bool {
        self.osc.bracketed_paste()
    }

    pub fn vt_modes(&self) -> octoii_stream::checkpoint::VtModeBits {
        self.osc.vt_modes()
    }

    pub fn last_command_output(&self) -> Option<String> {
        self.osc.last_command_output().map(str::to_owned)
    }

    pub fn last_command_exit_code(&self) -> Option<i32> {
        self.osc.last_command_exit_code()
    }

    pub fn last_region_output(&self) -> Option<String> {
        self.osc.last_region_output().map(str::to_owned)
    }

    pub fn is_explicitly_idle(&self) -> bool {
        self.osc
            .status()
            .is_some_and(|s| s.state == octoii_osc::open_osc::Osc7501State::Idle)
    }

    pub fn validate_prompt_click(&mut self, expected_prompt_id: &str) -> bool {
        self.osc.validate_prompt_click(expected_prompt_id)
    }

    pub fn clear_active_prompt(&mut self) {
        self.osc.clear_active_prompt();
    }

    pub fn last_resume(&self) -> Option<(String, String)> {
        let anchor = self.osc.last_resume()?;
        let tool = anchor
            .fields
            .get("tool")
            .or(anchor.cmd.as_ref())
            .or_else(|| anchor.fields.get("app"))
            .cloned()
            .unwrap_or_default();
        let resume_id = anchor
            .id
            .as_ref()
            .or_else(|| anchor.fields.get("resume_id"))
            .cloned()
            .unwrap_or_default();
        if tool.is_empty() && resume_id.is_empty() {
            None
        } else {
            Some((tool, resume_id))
        }
    }
}

/// Shared kernel runtime owned by `octoii-daemon`.
#[derive(Clone)]
pub struct KernelRuntime {
    size_owners: Arc<Mutex<BTreeMap<ProcId, SizeOwnerQueue>>>,
    wait_graph: Arc<Mutex<WaitGraph>>,
    revocations: Arc<RwLock<RevocationTable>>,
    revocation_tx: broadcast::Sender<RevocationNotice>,
    pty_pipelines: Arc<Mutex<BTreeMap<ProcId, Arc<Mutex<PtyPipeline>>>>>,
    vault: Arc<DaemonSecretVault>,
    proc_tokens: Arc<ProcTokenRegistry>,
    events: EventBus,
}

impl Default for KernelRuntime {
    fn default() -> Self {
        let (revocation_tx, _) = broadcast::channel(256);
        Self {
            size_owners: Arc::default(),
            wait_graph: Arc::default(),
            revocations: Arc::default(),
            revocation_tx,
            pty_pipelines: Arc::default(),
            vault: Arc::default(),
            proc_tokens: Arc::default(),
            events: EventBus::default(),
        }
    }
}

impl KernelRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_event_log(log_path: impl AsRef<std::path::Path>) -> std::io::Result<Self> {
        let events = EventBus::with_log_path(log_path)?;
        Ok(Self {
            events,
            ..Self::default()
        })
    }

    pub fn events(&self) -> &EventBus {
        &self.events
    }

    pub fn proc_tokens(&self) -> &ProcTokenRegistry {
        &self.proc_tokens
    }

    pub fn secret_vault(&self) -> Arc<DaemonSecretVault> {
        Arc::clone(&self.vault)
    }

    /// Starts a loopback-only `127.0.0.1:0` `vault.proxy` bound to this daemon's `DaemonSecretVault`,
    /// automatically honoring host `HTTPS_PROXY` / `ALL_PROXY` egress configuration when set.
    pub async fn bind_vault_proxy(&self) -> std::io::Result<VaultProxyServer> {
        let forwarder = HyperHttpForwarder::from_env().unwrap_or_default();
        VaultProxyServer::bind(
            Arc::clone(&self.vault),
            Arc::new(SystemHostResolver),
            Arc::new(forwarder),
        )
        .await
    }

    /// Registers a WaitGraph edge for `waiter -> targets`, rejecting cycles immediately with `EDEADLK`.
    pub fn register_wait(
        &self,
        waiter: ProcId,
        targets: impl IntoIterator<Item = ProcId>,
    ) -> Result<WaitLease, KernelError> {
        let mut graph = self
            .wait_graph
            .lock()
            .map_err(|_| KernelError::einternal("wait graph lock poisoned"))?;
        graph.register_wait(waiter, targets)?;
        Ok(WaitLease {
            graph: Arc::clone(&self.wait_graph),
            waiter,
        })
    }

    /// Claims or requests PTY `Size Owner` for a `Proc`, decoupled from writable input.
    pub fn claim_size(
        &self,
        proc_id: ProcId,
        attachment: TerminalAttachmentId,
        writable: bool,
        mode: SizeClaimMode,
        size: PtySize,
    ) -> Result<(SizeOwnerSnapshot, bool), KernelError> {
        let mut map = self
            .size_owners
            .lock()
            .map_err(|_| KernelError::einternal("size_owners lock poisoned"))?;
        let queue = map
            .entry(proc_id)
            .or_insert_with(|| SizeOwnerQueue::new(PtySize::default()));
        queue.claim(attachment, writable, mode, size)
    }

    /// Releases PTY `Size Owner` (or queued wait entry) and returns promoted owner snapshot.
    pub fn release_size(
        &self,
        proc_id: ProcId,
        attachment: TerminalAttachmentId,
    ) -> Option<(SizeOwnerSnapshot, bool)> {
        let mut map = self.size_owners.lock().ok()?;
        let queue = map.get_mut(&proc_id)?;
        Some(queue.release(attachment))
    }

    /// Registers a per-PTY `octoii-osc` + redactor + `octoii-stream` pipeline and returns its per-PTY HMAC env tokens.
    pub fn register_pty(
        &self,
        proc_id: ProcId,
        version: impl Into<String>,
    ) -> [(&'static str, String); 2] {
        self.register_pty_with_redactions(proc_id, version, &[])
    }

    /// Registers a per-PTY pipeline with additional secret strings scrubbed from PTY output.
    pub fn register_pty_with_redactions(
        &self,
        proc_id: ProcId,
        version: impl Into<String>,
        redacted_secrets: &[String],
    ) -> [(&'static str, String); 2] {
        let osc = PtyOscSession::new(version);
        let [t1, t2] = osc.env_tokens();
        let owned = [(t1.0, t1.1.to_string()), (t2.0, t2.1.to_string())];
        let mut secrets: Vec<&str> = redacted_secrets.iter().map(String::as_str).collect();
        secrets.push(owned[0].1.as_str());
        secrets.push(owned[1].1.as_str());
        let redactor = StreamingRedactor::new(secrets);
        if let Ok(mut map) = self.pty_pipelines.lock() {
            map.insert(
                proc_id,
                Arc::new(Mutex::new(PtyPipeline {
                    osc,
                    redactor,
                    batcher: FrameBatcher::new(),
                })),
            );
        }
        owned
    }

    /// Registers a sandboxed per-PTY pipeline with 4-bucket filtering, output secret redaction,
    /// and NO Tier-0 HMAC tokens.
    pub fn register_sandboxed_pty(
        &self,
        proc_id: ProcId,
        version: impl Into<String>,
        redacted_secrets: &[String],
    ) {
        let osc = PtyOscSession::new_sandboxed(version);
        let redactor = StreamingRedactor::new(redacted_secrets.iter().map(String::as_str));
        if let Ok(mut map) = self.pty_pipelines.lock() {
            map.insert(
                proc_id,
                Arc::new(Mutex::new(PtyPipeline {
                    osc,
                    redactor,
                    batcher: FrameBatcher::new(),
                })),
            );
        }
    }

    /// Returns a cloned handle to a proc's `PtyPipeline` so an active attachment can drain
    /// trailing output safely even after the proc exits and is removed from the table.
    pub fn pty_pipeline(&self, proc_id: ProcId) -> Option<Arc<Mutex<PtyPipeline>>> {
        let map = self.pty_pipelines.lock().ok()?;
        map.get(&proc_id).cloned()
    }

    /// Feeds raw PTY output through the 4-bucket OSC filter and adaptive Mode 2026 / 8ms batcher.
    pub fn feed_pty_output(
        &self,
        proc_id: ProcId,
        raw: &[u8],
        now_ms: u64,
    ) -> Option<(ProcessedPtyChunk, Option<EncodedFrame>)> {
        let pipe = self.pty_pipeline(proc_id)?;
        let mut guard = pipe.lock().ok()?;
        Some(guard.feed(raw, now_ms))
    }

    /// Removes all Ring 0 state associated with an exited `Proc`.
    pub fn remove_proc(&self, proc_id: ProcId) {
        if let Ok(mut map) = self.size_owners.lock() {
            map.remove(&proc_id);
        }
        if let Ok(mut g) = self.wait_graph.lock() {
            g.remove_proc(proc_id);
        }
        if let Ok(mut map) = self.pty_pipelines.lock() {
            map.remove(&proc_id);
        }
    }

    pub fn revoke_grant(&self, id: GrantId) {
        if let Ok(mut r) = self.revocations.write() {
            r.revoke_grant(id);
        }
        let _ = self.revocation_tx.send(RevocationNotice::Grant(id));
    }

    pub fn revoke_actor(&self, actor: ActorId) {
        if let Ok(mut r) = self.revocations.write() {
            r.revoke_actor(actor);
        }
        let _ = self.revocation_tx.send(RevocationNotice::Actor(actor));
    }

    pub fn is_actor_revoked(&self, actor: ActorId) -> bool {
        self.revocations
            .read()
            .is_ok_and(|r| r.is_actor_revoked(actor))
    }

    pub fn subscribe_revocations(&self) -> broadcast::Receiver<RevocationNotice> {
        self.revocation_tx.subscribe()
    }

    pub fn load_revocations(&self, table: RevocationTable) {
        if let Ok(mut r) = self.revocations.write() {
            *r = table;
        }
    }

    pub fn snapshot_revocations(&self) -> (Vec<GrantId>, Vec<ActorId>) {
        if let Ok(r) = self.revocations.read() {
            (r.revoked_grants(), r.revoked_actors())
        } else {
            (Vec::new(), Vec::new())
        }
    }

    pub fn verify_grant(
        &self,
        root_owner: ActorId,
        chain: &[SignedGrant],
        now_ms: u64,
        required_caps: Caps,
        session: Option<SessionId>,
        node: Option<NodeId>,
    ) -> Result<GrantClaims, KernelError> {
        let revocations = self
            .revocations
            .read()
            .map_err(|_| KernelError::einternal("revocations lock poisoned"))?;
        verify_grant_chain(
            root_owner,
            chain,
            &revocations,
            now_ms,
            required_caps,
            session,
            node,
        )
        .cloned()
    }

    pub fn evaluate_pressure(
        &self,
        level: PressureLevel,
        resource: PressureResource,
        notify_only: bool,
        procs: &[ProcResourceUsage],
    ) -> PressureAction {
        decide_pressure_action(level, resource, notify_only, procs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::KernelErrorCode;
    use octoii_osc::osc7901::{Osc7901Message, Osc7901Op, encode_osc7901_frame_signed};
    use octoii_stream::codec::decode_payload;

    #[test]
    fn kernel_runtime_integrates_osc_stream_wait_graph_and_size_owner() {
        let rt = KernelRuntime::new();
        let p1 = ProcId([1; 16]);
        let p2 = ProcId([2; 16]);

        // 1. WaitGraph detects A -> B -> A deadlock immediately and cleans up via RAII WaitLease.
        {
            let _lease_a = rt.register_wait(p1, [p2]).unwrap();
            let err = rt.register_wait(p2, [p1]).err().unwrap();
            assert_eq!(err.code, KernelErrorCode::Edeadlk);
        }
        // After _lease_a dropped, p2 -> p1 succeeds.
        let _lease_b = rt.register_wait(p2, [p1]).unwrap();

        // 2. PTY OSC + Stream pipeline strips signed OSC 7901, emits event, and batches cleanly.
        let tokens = rt.register_pty(p1, "0.0.1");
        let tok_7901 = tokens[1].1.as_bytes();
        let signed = encode_osc7901_frame_signed(
            &Osc7901Message {
                id: "m1".to_string(),
                op: Osc7901Op::Upsert,
                to: None,
                body: Some("hello".to_string()),
                body_ref: None,
                refs: vec![],
            },
            tok_7901,
        )
        .unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(b"ok:");
        raw.extend_from_slice(signed.as_bytes());
        raw.extend_from_slice(b"\x1b]52;c;?\x07");

        let (processed, encoded) = rt.feed_pty_output(p1, &raw, 100).unwrap();
        assert_eq!(processed.clean_output, b"ok:");
        assert_eq!(processed.signed_messages.len(), 1);
        let decoded = decode_payload(&encoded.unwrap()).unwrap();
        assert_eq!(decoded.as_ref(), b"ok:");
        assert_eq!(rt.pty_pipeline(p1).unwrap().lock().unwrap().last_resume(), None);

        let tok_7577 = tokens[0].1.as_bytes();
        let mut r_fields = BTreeMap::new();
        r_fields.insert("tool".to_string(), "codex".to_string());
        r_fields.insert("id".to_string(), "res-99".to_string());
        let signed_7577 =
            octoii_osc::open_osc::encode_osc7577_frame_signed(&r_fields, tok_7577).unwrap();
        let (proc_7577, _) = rt.feed_pty_output(p1, signed_7577.as_bytes(), 101).unwrap();
        assert!(proc_7577.clean_output.is_empty());
        assert_eq!(
            rt.pty_pipeline(p1).unwrap().lock().unwrap().last_resume(),
            Some(("codex".to_string(), "res-99".to_string()))
        );

        // 3. SizeOwner arbitration works per-Proc.
        let (snap, resized) = rt
            .claim_size(
                p1,
                TerminalAttachmentId(10),
                true,
                SizeClaimMode::Request,
                PtySize { cols: 120, rows: 40 },
            )
            .unwrap();
        assert_eq!(snap.owner, Some(TerminalAttachmentId(10)));
        assert!(resized);

        // 4. Pressure PSI parser & classification.
        let psi = pressure::parse_linux_psi(
            "some avg10=65.00 avg60=10.00 avg300=2.00 total=99\nfull avg10=30.00 avg60=5.00 avg300=1.00 total=42\n",
        );
        assert_eq!(pressure::classify_psi(psi), PressureLevel::Critical);
        assert_eq!(
            pressure::classify_disk_available_percent(2),
            PressureLevel::Critical
        );
        assert_eq!(
            pressure::classify_disk_available_percent(50),
            PressureLevel::Normal
        );
    }
}
