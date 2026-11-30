//! Signed local capabilities for the shared durable CodeMode entry point.

#[cfg(any(feature = "harnesses", test))]
use std::rc::Weak;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc, time::Duration};

#[cfg(any(feature = "harnesses", test))]
use ed25519_dalek::Signer as _;
use ed25519_dalek::{Signature, SigningKey};
use octoii_client::ipc::{CodeModeProgress, CodeModeRequest, OperationError};
use octoii_core::{
    agent::{CodeModeIntent, CodeModeReceipt, CodeModeStatus, InboxItem},
    driver::{DriverBinding, ExternalBindingState, HarnessInstanceRef},
    schema::{META, ThreadMeta, decode, scope_id},
};
use octoii_runtime::hosting::Node;
use serde::{Deserialize, Serialize};
use siphon_db::KeyRange;
use siphon_durable::{Clock, EVENT_PREFIX, ReadScopeCx};
use siphon_store::ScopeId;
use tokio::time::timeout;

const TOKEN_DOMAIN: &[u8] = b"octoii/v4/codemode capability\0";
const REQUEST_TIMEOUT_MS: u64 = 44_000;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(REQUEST_TIMEOUT_MS);

pub(crate) struct CodemodeTokens {
    key: SigningKey,
    current: RefCell<BTreeMap<ScopeId, [u8; 16]>>,
}

#[cfg(any(feature = "harnesses", test))]
pub(crate) struct CodeModeLease {
    scope: ScopeId,
    launch: [u8; 16],
    tokens: Weak<CodemodeTokens>,
}

#[cfg(any(feature = "harnesses", test))]
impl Drop for CodeModeLease {
    fn drop(&mut self) {
        if let Some(tokens) = self.tokens.upgrade() {
            let mut current = tokens.current.borrow_mut();
            if current.get(&self.scope) == Some(&self.launch) {
                current.remove(&self.scope);
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    thread: String,
    #[serde(with = "scope_id")]
    scope: ScopeId,
    instance: HarnessInstanceRef,
    launch: [u8; 16],
}

impl CodemodeTokens {
    pub(crate) fn new() -> Self {
        Self {
            key: SigningKey::generate(&mut rand::rngs::OsRng),
            current: RefCell::default(),
        }
    }

    #[cfg(any(feature = "harnesses", test))]
    pub(crate) fn issue(
        self: &Rc<Self>,
        thread: &str,
        scope: ScopeId,
        instance: &HarnessInstanceRef,
    ) -> crate::Result<(String, CodeModeLease)> {
        let launch = rand::random();
        let payload = octoii_core::schema::encode(&Grant {
            thread: thread.into(),
            scope,
            instance: instance.clone(),
            launch,
        })
        .map_err(crate::Error::from)?;
        let signature = self.key.sign(&[TOKEN_DOMAIN, payload.as_ref()].concat());
        let token = format!(
            "{}.{}",
            hex::encode(payload),
            hex::encode(signature.to_bytes())
        );
        self.current.borrow_mut().insert(scope, launch);
        Ok((
            token,
            CodeModeLease {
                scope,
                launch,
                tokens: Rc::downgrade(self),
            },
        ))
    }

    fn verify(&self, token: &str) -> Option<Grant> {
        if token.len() > 4096 {
            return None;
        }
        let (payload, signature) = token.split_once('.')?;
        let payload = hex::decode(payload).ok()?;
        let signature = Signature::from_slice(&hex::decode(signature).ok()?).ok()?;
        self.key
            .verifying_key()
            .verify_strict(&[TOKEN_DOMAIN, &payload].concat(), &signature)
            .ok()?;
        let grant: Grant = decode(&payload).ok()?;
        (self.current.borrow().get(&grant.scope) == Some(&grant.launch)).then_some(grant)
    }

    pub(crate) async fn execute(
        self: &Rc<Self>,
        node: &Rc<Node>,
        request: CodeModeRequest,
        progress: Option<tokio::sync::mpsc::Sender<CodeModeProgress>>,
    ) -> Result<CodeModeReceipt, OperationError> {
        let denied =
            || OperationError::Rejected("CodeMode capability is invalid or revoked".into());
        let profile = node.profile();
        let grant = self.verify(&request.token).ok_or_else(denied)?;
        let ingress_deadline_ms = profile.clock().now_ms().saturating_add(REQUEST_TIMEOUT_MS);
        let summary = profile
            .thread(&grant.thread)
            .await
            .map_err(OperationError::from)?;
        if summary.scope_id != grant.scope || grant.instance.host != profile.device_id() {
            return Err(denied());
        }
        let scope = profile.scope(grant.scope).map_err(OperationError::from)?;
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.map_err(rejected)?;
        let bytes = reader
            .get(&snapshot, META)
            .await
            .map_err(rejected)?
            .ok_or_else(denied)?;
        let metadata: ThreadMeta = decode(bytes.as_ref()).map_err(rejected)?;
        if metadata.driver_binding
            != (DriverBinding::External {
                instance: grant.instance.clone(),
                state: ExternalBindingState::Ready,
            })
        {
            return Err(denied());
        }
        let intent = CodeModeIntent {
            scope: grant.scope,
            instance: grant.instance,
            expires_ms: ingress_deadline_ms,
            idempotency_key: request.idempotency_key,
            operation: request.operation,
        };
        intent.validate().map_err(rejected)?;
        let hash = intent.input_hash().map_err(rejected)?;
        let call_id = intent.call_id().map_err(rejected)?;
        let key = intent.receipt_key().map_err(rejected)?;
        let immutable_receipt = |bytes: &[u8]| -> Result<CodeModeReceipt, OperationError> {
            let receipt: CodeModeReceipt = decode(bytes).map_err(rejected)?;
            if receipt.input_hash != hash {
                return Err(OperationError::Rejected(
                    "the CodeMode idempotency key was already used for different input".into(),
                ));
            }
            Ok(receipt)
        };
        if let Some(result) = reader.get(&snapshot, &key).await.map_err(rejected)? {
            return immutable_receipt(result.as_ref());
        }
        let mut changed = reader
            .watch_range(KeyRange::prefix(&key))
            .await
            .map_err(rejected)?;
        let mut events = reader
            .watch_range(KeyRange::prefix(EVENT_PREFIX))
            .await
            .map_err(rejected)?;
        let mut cursor = ReadScopeCx::at(reader, &snapshot)
            .event_cursor()
            .await
            .map_err(rejected)?;
        // The leased inbox transaction publishes the reservation and tool
        // directive together. A disconnected client can poll the same receipt.
        let worker_node = Rc::clone(node);
        let authority = Rc::clone(self);
        let token = request.token;
        let thread = grant.thread;
        let mut submit = tokio::task::spawn_local(async move {
            if authority.verify(&token).is_none() {
                return Err(crate::Error::InvalidService(
                    "CodeMode capability was revoked before submission",
                ));
            }
            worker_node
                .submit(&thread, InboxItem::CodeMode(intent))
                .await
        });
        let result = timeout(REQUEST_TIMEOUT, async {
            let mut submitted = false;
            loop {
                let snap = reader.snapshot().await.map_err(rejected)?;
                if let Some(progress) = &progress {
                    let at = ReadScopeCx::at(reader, &snap);
                    let upto = at.event_cursor().await.map_err(rejected)?;
                    while cursor < upto {
                        let end = upto.min(cursor.saturating_add(64));
                        for (_, bytes) in at.read_events_range(cursor + 1..=end).await.map_err(rejected)? {
                            if let Ok(octoii_core::agent::ThreadEvent::ScriptProgress { outer_call_id, generation, event }) = decode(&bytes)
                                && outer_call_id == call_id
                            {
                                let _ = progress.try_send(CodeModeProgress { generation, event });
                            }
                        }
                        cursor = end;
                    }
                }
                if let Some(result) = reader.get(&snap, &key).await.map_err(rejected)? {
                    let receipt = immutable_receipt(result.as_ref())?;
                    if !matches!(receipt.status, CodeModeStatus::Pending) {
                        return Ok(receipt);
                    }
                }
                tokio::select! {
                    result = &mut submit, if !submitted => {
                        result.map_err(rejected)?.map_err(OperationError::from)?;
                        submitted = true;
                    }
                    notification = changed.recv() => {
                        if notification.map_err(rejected)?.is_none() {
                            return Err(OperationError::Rejected("CodeMode receipt watch closed".into()));
                        }
                    }
                    notification = events.recv(), if progress.is_some() => {
                        if notification.map_err(rejected)?.is_none() {
                            return Err(OperationError::Rejected("CodeMode progress watch closed".into()));
                        }
                    }
                }
            }
        }).await;
        result.unwrap_or(Ok(CodeModeReceipt {
            input_hash: hash,
            status: CodeModeStatus::Pending,
        }))
    }
}

fn rejected(error: impl std::fmt::Display) -> OperationError {
    OperationError::Rejected(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use octoii_client::ipc::{execute_code_mode, execute_code_mode_with_progress};
    use octoii_core::{
        agent::{CodeModeOperation, ThreadEvent},
        catalog::{HarnessInstanceDescriptor, harness_instance_key},
        driver::HarnessDriverKind,
        extension::LocalFuture,
        permissions::Mode,
    };
    use octoii_runtime::{
        ExecutionHost, NodeConfig, WorkspaceTools,
        harness::{HarnessConnection, HarnessHost},
    };
    use siphon_store::DeviceId;

    use super::*;

    #[test]
    fn capabilities_bind_grant_to_current_connection_and_daemon() {
        let tokens = Rc::new(CodemodeTokens::new());
        let instance = HarnessInstanceRef {
            driver: HarnessDriverKind::Codex,
            host: DeviceId([3; 32]),
            instance_id: "fixture".into(),
        };
        let (token, lease) = tokens.issue("thread", ScopeId([7; 16]), &instance).unwrap();
        let grant = tokens.verify(&token).unwrap();
        assert_eq!(grant.thread, "thread");
        assert_eq!(grant.scope, ScopeId([7; 16]));
        assert_eq!(grant.instance, instance);
        assert!(CodemodeTokens::new().verify(&token).is_none());
        assert!(tokens.verify(&format!("{token}00")).is_none());
        let (next, next_lease) = tokens.issue("thread", ScopeId([7; 16]), &instance).unwrap();
        assert!(tokens.verify(&token).is_none());
        drop(lease);
        assert!(tokens.verify(&next).is_some());
        drop(next_lease);
        assert!(tokens.verify(&next).is_none());
    }

    struct CodeModeHost(crate::HostExecution);

    struct NeverOpen;

    #[async_trait::async_trait(?Send)]
    impl HarnessHost for NeverOpen {
        async fn connect(&self, _: &Path) -> octoii_runtime::Result<Rc<dyn HarnessConnection>> {
            panic!("standalone CodeMode must not invoke a provider turn")
        }
    }

    impl ExecutionHost for CodeModeHost {
        fn workspace<'a>(
            &'a self,
            profile: &'a crate::LocalProfile,
            metadata: &'a ThreadMeta,
            prepared: Option<&'a Path>,
        ) -> LocalFuture<'a, WorkspaceTools> {
            self.0.workspace(profile, metadata, prepared)
        }

        fn harness<'a>(
            &'a self,
            _: &'a crate::LocalProfile,
            _: &'a ThreadMeta,
            _: &'a HarnessInstanceDescriptor,
        ) -> LocalFuture<'a, Rc<dyn HarnessHost>> {
            Box::pin(async { Ok(Rc::new(NeverOpen) as Rc<dyn HarnessHost>) })
        }
    }

    #[tokio::test]
    async fn code_mode_reserves_once_and_publishes_full_cjk_as_an_artifact() {
        tokio::task::LocalSet::new().run_until(Box::pin(async {
            let scratch = tempfile::tempdir_in("/tmp").unwrap();
            let directory = scratch.path().join("profile");
            let worktree = scratch.path().join("workspace");
            std::fs::create_dir(&worktree).unwrap();
            let profile = crate::LocalProfile::init(&directory).await.unwrap();
            let workspace = profile.register_workspace(worktree).await.unwrap();
            let instance = HarnessInstanceRef {
                driver: HarnessDriverKind::Codex,
                host: profile.device_id(),
                instance_id: "fixture".into(),
            };
            let descriptor = HarnessInstanceDescriptor {
                identity: instance.clone(), name: "Fixture".into(), notes: String::new(), capabilities: Default::default(),
            };
            profile.set_catalog(harness_instance_key(&instance), &descriptor).await.unwrap();
            let thread = profile.create_harness_thread("CodeMode".into(), "mock".into(), &workspace.id, Mode::Default, instance.clone(), None).await.unwrap();
            let node = Rc::new(Node::new(profile, NodeConfig::default(), Rc::new(CodeModeHost(crate::HostExecution::default()))));
            let tokens = Rc::new(CodemodeTokens::new());
            let (token, _lease) = tokens.issue(&thread.id, thread.scope_id, &instance).unwrap();
            let server = crate::ipc::IpcServer::bind(&directory).await.unwrap();
            let (stop, shutdown) = tokio::sync::watch::channel(());
            let server = tokio::task::spawn_local(server.serve(
                Rc::clone(&node),
                octoii_client::reactive::ReactiveStore::default(),
                Rc::default(),
                Rc::clone(&tokens),
                shutdown,
            ));
            let request = |code: &str| CodeModeRequest {
                token: token.clone(), idempotency_key: "one".into(), operation: CodeModeOperation::Execute { code: code.into() },
            };
            let code = "progress({stage:'fixture'}); return {body: '汉'.repeat(9000), fs: typeof tools.fs};";
            let mut progress = Vec::new();
            let receipt = execute_code_mode_with_progress(&directory, request(code), |event| progress.push(event)).await.unwrap();
            assert_eq!(progress[0].event.data["stage"], "fixture");
            let CodeModeStatus::Complete { output, is_error: false } = receipt.status else { panic!("{receipt:?}") };
            assert_eq!(output["truncated"], true);
            assert!(serde_json::to_vec(&output).unwrap().len() < 24_000);
            let artifact = output["artifact_id"].as_str().unwrap();
            let bytes = node.profile().read_artifact_file(&thread.id, artifact, "output.json", (0, 48 * 1024), None).await.unwrap();
            let full: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(full["return"]["body"].as_str().unwrap().chars().count(), 9000);
            assert_eq!(full["return"]["fs"], "undefined");
            let repeated = execute_code_mode(&directory, request(code)).await.unwrap();
            assert!(matches!(repeated.status, CodeModeStatus::Complete { output: replayed, .. } if replayed == output));
            assert!(execute_code_mode(&directory, request("return 0")).await.is_err());
            let mut forged = request(code);
            forged.token.push('0');
            assert!(execute_code_mode(&directory, forged).await.is_err());
            let events = node.profile().history(&thread.id).await.unwrap();
            assert_eq!(events.iter().filter(|(_, event)| matches!(event, ThreadEvent::ToolCall(call) if call.name == "execute")).count(), 1);
            stop.send(()).unwrap();
            server.await.unwrap().unwrap();
        })).await;
    }
}
