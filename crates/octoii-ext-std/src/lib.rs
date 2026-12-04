//! Standard tools and their per-thread capability composition.
mod artifact;
mod base;
mod coding;
mod delegate;
pub mod git;
pub mod image_input;
pub mod mcp;
pub mod memory;
mod process;
mod question;
mod script;
mod secret;
mod services;
mod shell;
mod storage;
mod terminal;
mod thread;
mod tool_schema;
mod view;
mod watch;
mod web_fetch;
pub mod web_search;
mod workspace;
mod workspace_tools;

use base::BaseExtension;
pub use delegate::HandoffProfile;
pub use git::GitExtension;
pub use image_input::prepare_image;
pub use memory::{MemoryChange, MemoryHost, MemoryOutcome};
pub use process::{
    ManagedProcessControl, OUTPUT_CREDIT, managed_process_control, managed_shell_launch,
    managed_shell_output, managed_status_json, managed_terminal_launch, write_terminal_input,
};
pub use script::{ScriptResidency, ScriptStepping};
pub use secret::{IssuedSecretRef, SecretConsumer, SecretGrantSource, SecretHost};
pub use services::ToolServices;
pub use storage::{BlobLoader, BlobStager};
pub use thread::{ChildDispatch, ChildKind, ThreadHost, ThreadWait};
pub use workspace_tools::{WorkspaceHost, WorkspacePatch, WorkspaceRequest, WorktreeAction};

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    agent::{ToolEffectOutput, ViewMutation},
    view::{DurableView, ViewPayload},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid tool input: {0}")]
    Invalid(String),
    #[error("tool access denied: {0}")]
    Denied(String),
    #[error("artifact revision has changed to {0}")]
    RevisionConflict(u64),
    #[error("missing {0}")]
    Missing(&'static str),
    #[error("transport ended without a confirmed tool outcome")]
    OutcomeUnknown,
    #[error("{0}")]
    External(String),
    #[error(transparent)]
    Sandbox(#[from] siphon_sandbox::SandboxError),
    #[error(transparent)]
    Store(#[from] siphon_db::DbError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Error {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub fn external(message: impl std::fmt::Display) -> Self {
        Self::External(message.to_string())
    }
}

pub(crate) fn args<T: DeserializeOwned>(input: Value) -> Result<T> {
    serde_json::from_value(input).map_err(|error| Error::invalid(error.to_string()))
}

fn tool_result(result: Result<Value>) -> ToolEffectOutput {
    with_result(ToolEffectOutput::default(), result)
}

fn with_result(mut output: ToolEffectOutput, result: Result<Value>) -> ToolEffectOutput {
    match result {
        Ok(result) => {
            output.result = result;
            output
        }
        Err(error) => tool_error(error),
    }
}

fn tool_error(error: Error) -> ToolEffectOutput {
    let status = if matches!(error, Error::OutcomeUnknown) {
        octoii_core::agent::ToolEffectStatus::Unknown
    } else {
        octoii_core::agent::ToolEffectStatus::Confirmed
    };
    let result = match error {
        Error::OutcomeUnknown => json!({"error":error.to_string(),"status":"unknown"}),
        Error::RevisionConflict(current_rev) => {
            json!({"error":error.to_string(),"code":"revision_conflict","current_rev":current_rev})
        }
        Error::Invalid(_) => json!({"error":error.to_string(),"code":"invalid_arguments"}),
        _ => json!({"error":error.to_string()}),
    };
    ToolEffectOutput {
        is_error: true,
        status,
        result,
        ..Default::default()
    }
}

fn effect_resource_id(kind: &str, effect_id: DispatchId) -> String {
    format!("{kind}-{}-0", hex::encode(effect_id.0))
}

fn present_view(
    output: &mut ToolEffectOutput,
    id: String,
    title: String,
    content: ViewPayload,
) -> DurableView {
    let view = DurableView {
        id,
        title,
        revision: 0,
        open: true,
        content,
    };
    output.views.push(ViewMutation::Put(view.clone()));
    view
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::{rc::Rc, sync::Arc};

    use crate::mcp::McpClient;
    use ed25519_dalek::SigningKey;
    use octoii_core::llm::ToolCall;
    use octoii_core::routing::DeviceSelector;
    use octoii_core::schema::{artifact_key, encode, event_key};
    use octoii_core::{
        agent::{
            ArtifactMutation, Invocation, ScriptAction, ScriptCheckpoint, SettledBatch,
            SettledCall, ThreadEvent, ToolEffectInput, script_key,
        },
        declarations::{ToolCaller, ToolDeclaration, ToolExposure, ToolInvocation},
        extension::{Extension, ExtensionRegistrar, LocalFuture, Registrar, Tool},
        permissions::{Effect, Mode, ToolAccess},
        schema::Audience,
    };
    use siphon_db::{BlobStore, InlineWorkPool, Scope, ScopeConfig};
    use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};
    use siphon_store::{
        CipherSuite, Codec, DeviceId, Durability, EncryptedChunkAccess, HlcTimestamp, MemStore,
        Padding, Permission, ScopeId, ScopeKey, StaticMembership,
    };

    type TestScope =
        Scope<Arc<MemStore>, Arc<MemStore>, Arc<StaticMembership>, Arc<StaticMembership>>;

    fn test_scope() -> Rc<TestScope> {
        let scope_id = ScopeId([18; 16]);
        let signer = SigningKey::from_bytes(&[12; 32]);
        let writer = DeviceId(signer.verifying_key().to_bytes());
        let mut member = StaticMembership::new();
        member.set_permissions(scope_id, writer, [Permission::Read, Permission::Write]);
        member.insert_scope_key(scope_id, 0, ScopeKey([42; 32]));
        let member = Arc::new(member);
        let store = Arc::new(MemStore::new());
        Rc::new(Scope::new(
            siphon_db::ScopeReader::new(
                EncryptedChunkAccess::new(
                    Arc::clone(&store),
                    Arc::clone(&member),
                    CipherSuite::XChaCha20Poly1305,
                    Codec::None,
                    Padding::None,
                ),
                store,
                member,
                ScopeConfig::new(scope_id),
                std::sync::Arc::new(siphon_db::NodeCache::default()),
            ),
            signer,
            InlineWorkPool,
        ))
    }

    fn test_services(
        temp: &tempfile::TempDir,
        scope: Rc<TestScope>,
    ) -> ToolServices<LocalExecutor> {
        let root = temp.path().canonicalize().unwrap();
        let paths = PathPolicy::new([root.clone()]).unwrap();
        ToolServices::new(
            LocalExecutor::new(paths, PlatformSandbox::None),
            Some(root),
            scope,
            Rc::new(|| 1_000),
            None,
        )
    }

    struct RegisteredTools {
        registrar: Registrar,
        blobs: Rc<BlobStager>,
    }

    impl RegisteredTools {
        fn new(services: &ToolServices<LocalExecutor>) -> Self {
            Self::with_registrar(services, Registrar::default())
        }

        fn with_registrar(
            services: &ToolServices<LocalExecutor>,
            mut registrar: Registrar,
        ) -> Self {
            services.register_standard(&mut registrar).unwrap();
            Self {
                registrar,
                blobs: services.blob_stager(),
            }
        }

        async fn run(&self, id: DispatchId, input: ToolEffectInput) -> ToolEffectOutput {
            let tool = match self.registrar.tool_for(&input) {
                Ok(tool) => tool,
                Err(error) => return tool_error(Error::Denied(error)),
            };
            let mut output = tool.exec(id, input).await.unwrap();
            self.blobs.bound_output(id, &mut output).await.unwrap();
            output
        }
    }

    fn test_input(audience: Audience, name: &str, arguments: Value) -> ToolEffectInput {
        ToolEffectInput {
            call: ToolCall {
                id: "call".into(),
                name: name.into(),
                arguments,
            },
            selector: DeviceSelector::Local,
            caller: ToolCaller::OctoiiNative,
            mode: Mode::Default,
            approval_requirement: None,
            managed_approval: None,
            approval: None,
            idempotency: None,
            invocation: Invocation::Direct,
            writes: octoii_core::permissions::Writes::Workspace,
            audience,
            workspace_id: None,
        }
    }

    fn in_script(mut input: ToolEffectInput) -> ToolEffectInput {
        input.invocation = Invocation::Script;
        input
    }

    #[tokio::test]
    async fn artifact_bytes_survive_source_removal_and_scope_publication() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let tools = RegisteredTools::new(&test_services(&temp, scope.clone()));
        let binary = [0x50, 0x4b, 0, 0x80, 0xff];
        let source = temp.path().join("source.zip");
        std::fs::write(&source, binary).unwrap();
        let input = test_input(
            Audience::Root,
            "artifact.create",
            json!({
                "title": "Example artifact",
                "files": { "README.md": "# Example" },
                "local_files": { "archive.zip": "source.zip" },
            }),
        );
        let output = tools.run(DispatchId([1; 16]), in_script(input)).await;
        assert!(!output.is_error, "{}", output.result);
        assert_eq!(output.views.len(), 1);
        let [ArtifactMutation::Put(manifest)] = output.artifacts.as_slice() else {
            panic!("expected one artifact mutation");
        };
        assert_eq!(manifest.files["archive.zip"].media_type, "application/zip");
        let staged = tools.blobs.staged_blobs();
        assert_eq!(staged.len(), 2);
        assert!(
            manifest
                .files
                .values()
                .all(|file| staged.contains(&file.blob))
        );
        let mut tx = scope.begin().await.unwrap();
        tx.put(artifact_key(&manifest.id), encode(manifest).unwrap())
            .unwrap();
        scope
            .commit(
                tx,
                HlcTimestamp {
                    physical_ms: 1_000,
                    logical: 0,
                    node_id: 0,
                },
                Durability::FullSync,
            )
            .await
            .unwrap();
        tools.blobs.release_published_blobs();
        assert!(tools.blobs.staged_blobs().is_empty());
        std::fs::remove_file(&source).unwrap();

        let input = test_input(
            Audience::Explorer,
            "artifact.read",
            json!({
                "id": manifest.id, "path": "archive.zip",
            }),
        );
        let output = tools.run(DispatchId([2; 16]), in_script(input)).await;
        assert!(!output.is_error, "{}", output.result);
        assert_eq!(
            STANDARD
                .decode(output.result["base64"].as_str().unwrap())
                .unwrap(),
            binary
        );
    }

    #[tokio::test]
    async fn artifact_edits_only_stage_the_changed_file_and_reject_stale_revisions() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use octoii_core::view::ArtifactManifest;

        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let tools = RegisteredTools::new(&test_services(&temp, scope.clone()));
        let invoke = |name, arguments| in_script(test_input(Audience::Working, name, arguments));
        let created = tools
            .run(
                DispatchId([10; 16]),
                invoke(
                    "artifact.create",
                    json!({
                        "title":"Published", "files":{"notes.txt":"prior","readme.txt":"unchanged"}
                    }),
                ),
            )
            .await;
        let [ArtifactMutation::Put(initial)] = created.artifacts.as_slice() else {
            panic!("create output: {}", created.result);
        };
        let publish = |manifest: &ArtifactManifest, time_ms| {
            let scope = scope.clone();
            let key = artifact_key(&manifest.id);
            let value = encode(manifest).unwrap();
            async move {
                let mut tx = scope.begin().await.unwrap();
                tx.put(key, value).unwrap();
                scope
                    .commit(
                        tx,
                        HlcTimestamp {
                            physical_ms: time_ms,
                            logical: 0,
                            node_id: 0,
                        },
                        Durability::FullSync,
                    )
                    .await
                    .unwrap();
            }
        };
        publish(initial, 1_000).await;
        tools.blobs.release_published_blobs();

        let edit = json!({"id":initial.id,"expected_rev":1,"edits":[{"path":"notes.txt","operation":{"kind":"replace","old":"prior","new":"current"}}]});
        let updated = tools
            .run(
                DispatchId([11; 16]),
                invoke("artifact.update", edit.clone()),
            )
            .await;
        let [
            ArtifactMutation::Update {
                manifest: next,
                expected_rev: 1,
            },
        ] = updated.artifacts.as_slice()
        else {
            panic!("edit output: {}", updated.result);
        };
        assert_eq!(next.revision, 2);
        assert_eq!(next.files["readme.txt"], initial.files["readme.txt"]);
        assert_ne!(
            next.files["notes.txt"].blob,
            initial.files["notes.txt"].blob
        );
        assert!(updated.views.is_empty());
        assert_eq!(
            tools.blobs.staged_blobs(),
            [next.files["notes.txt"].blob.clone()]
        );
        publish(next, 1_001).await;

        let conflict = tools
            .run(DispatchId([12; 16]), invoke("artifact.update", edit))
            .await;
        assert!(conflict.is_error);
        assert_eq!(conflict.result["current_rev"], 2);
        assert!(conflict.artifacts.is_empty());
        let current = tools
            .run(
                DispatchId([13; 16]),
                invoke("artifact.read", json!({"id":initial.id,"path":"notes.txt"})),
            )
            .await;
        assert_eq!(
            STANDARD
                .decode(current.result["base64"].as_str().unwrap())
                .unwrap(),
            b"current"
        );
        let snapshot = scope.reader().snapshot().await.unwrap();
        let previous = BlobStore::new(scope.reader().chunks(), snapshot.crypto())
            .read_range(&initial.files["notes.txt"].blob, 0, 5)
            .await
            .unwrap();
        assert_eq!(previous.as_ref(), b"prior");
    }

    #[tokio::test]
    async fn script_yields_before_io_and_enforces_audience() {
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let tools = RegisteredTools::new(&test_services(&temp, scope.clone()));
        let code = json!({"code":"await tools.fs.write({path:'created.txt',content:'example'}); return 7;"});
        let denied = tools
            .run(
                DispatchId([1; 16]),
                test_input(Audience::Explorer, "execute", code.clone()),
            )
            .await;
        assert!(denied.is_error);
        assert!(!temp.path().join("created.txt").exists());
        let yielded = tools
            .run(
                DispatchId([2; 16]),
                test_input(Audience::Working, "execute", code),
            )
            .await;
        assert!(!yielded.is_error, "{}", yielded.result);
        let script = yielded.script.unwrap();
        let ScriptAction::Wait(calls) = script.action else {
            panic!("expected script call")
        };
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function, "fs.write");
        assert_eq!(script.checkpoint.unwrap().began_ms, 1000);
        assert!(!temp.path().join("created.txt").exists());
    }

    struct HostProbe(Rc<std::cell::Cell<usize>>);

    impl Extension for HostProbe {
        fn name(&self) -> &str {
            "host_probe"
        }
        fn title(&self) -> &str {
            "Host probe"
        }
        fn description(&self) -> &str {
            "Extension supplied by the host"
        }
        fn build(
            self: Box<Self>,
            registrar: &mut ExtensionRegistrar<'_>,
        ) -> std::result::Result<(), String> {
            registrar.tool(Rc::new(*self))
        }
    }

    impl Tool for HostProbe {
        fn placement(&self) -> octoii_core::extension::ToolPlacement {
            octoii_core::extension::ToolPlacement::Local
        }

        fn declaration(&self) -> ToolDeclaration {
            tool_schema::native(
                "host_probe.read",
                ToolExposure::Platform,
                ToolInvocation::Script,
                "Read host probe information",
                json!({"type":"object"}),
            )
        }
        fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
            Ok(Effect::Reads)
        }
        fn access(&self) -> ToolAccess {
            ToolAccess::All
        }
        fn exec<'a>(
            &'a self,
            _: DispatchId,
            input: ToolEffectInput,
        ) -> LocalFuture<'a, ToolEffectOutput> {
            Box::pin(async move {
                self.0.set(self.0.get() + 1);
                Ok(tool_result(Ok(input.call.arguments)))
            })
        }
    }

    async fn publish_settlement(
        scope: &TestScope,
        checkpoint: &mut ScriptCheckpoint,
        call_id: u32,
        result_seq: u64,
        time_ms: i64,
        result: ToolEffectOutput,
    ) {
        let mut tx = scope.begin().await.unwrap();
        tx.put(
            event_key(result_seq),
            encode(&ThreadEvent::ScriptToolResult {
                outer_call_id: "call".into(),
                call_id: format!("script-call-{call_id}"),
                output: result.result,
                is_error: result.is_error,
            })
            .unwrap(),
        )
        .unwrap();
        let batch_seq = result_seq + 1_000;
        tx.put(
            event_key(batch_seq),
            encode(&ThreadEvent::ScriptSettlementBatch {
                outer_call_id: "call".into(),
                generation: checkpoint.generation,
                previous: checkpoint.history.latest,
                batch: SettledBatch {
                    time_ms,
                    settlements: vec![SettledCall {
                        call_id,
                        result_seq,
                    }],
                },
            })
            .unwrap(),
        )
        .unwrap();
        checkpoint.history.batches += 1;
        checkpoint.history.latest = Some(batch_seq);
        tx.put(script_key("call"), encode(checkpoint).unwrap())
            .unwrap();
        scope
            .commit(
                tx,
                HlcTimestamp {
                    physical_ms: time_ms as u64,
                    logical: 0,
                    node_id: 0,
                },
                Durability::FullSync,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_discovers_host_tools_and_replays_interleaved_await_from_blobs() {
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let services = test_services(&temp, scope.clone());
        let calls = Rc::new(std::cell::Cell::new(0));
        let mut registrar = Registrar::default();
        registrar
            .extension(Box::new(HostProbe(calls.clone())))
            .unwrap();
        let tools = RegisteredTools::with_registrar(&services, registrar);
        let source = format!(
            "/*{}*/{}",
            "x".repeat(29 * 1024),
            r#"
            const before = Date.now();
            const [found] = search('host_probe');
            const probe = found.name.split('.').reduce((object, part) => object[part], tools);
            const p1 = probe({value:'first'});
            const p2 = tools.host_probe.read({value:'second'});
            const first = await p1;
            const third = await tools.host_probe.read({value:'third', before, after:Date.now()});
            try {
                await p2;
            } catch (error) {
                return [first.value, third.value, error.message, Date.now(), search('host_probe')[0].name];
            }
            "#,
        );
        let initial = tools
            .run(
                DispatchId([1; 16]),
                test_input(Audience::Explorer, "execute", json!({"code": source})),
            )
            .await;
        assert!(!initial.is_error, "{}", initial.result);
        let initial = initial.script.unwrap();
        let ScriptAction::Wait(initial_calls) = initial.action else {
            panic!("expected pending calls")
        };
        assert_eq!(
            initial_calls.iter().map(|call| call.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(initial_calls[0].function, "host_probe.read");
        assert_eq!(calls.get(), 0);
        let mut checkpoint = initial.checkpoint.unwrap();
        assert_eq!(checkpoint.history.batches, 0);
        assert!(encode(&checkpoint).unwrap().len() < 1024);
        assert_eq!(tools.blobs.staged_blobs().len(), 2);

        let mut first = test_input(
            Audience::Explorer,
            &initial_calls[0].function,
            initial_calls[0].arguments.clone(),
        );
        first.invocation = Invocation::Script;
        let first = tools.run(DispatchId([2; 16]), first).await;
        assert_eq!(calls.get(), 1);
        publish_settlement(&scope, &mut checkpoint, 1, 10, 2000, first).await;
        tools.blobs.release_published_blobs();

        // The cold path starts from the frozen catalog after the host contribution changes.
        let cold_services =
            test_services(&temp, scope.clone()).with_script_stepping(ScriptStepping::ColdReplay);
        let cold = RegisteredTools::new(&cold_services);
        let input = test_input(Audience::Explorer, "execute", Value::Null);
        let resumed = tools.run(DispatchId([3; 16]), input.clone()).await;
        let oracle = cold.run(DispatchId([3; 16]), input.clone()).await;
        assert_eq!(encode(&resumed).unwrap(), encode(&oracle).unwrap());
        assert!(!resumed.is_error, "{}", resumed.result);
        let resumed = resumed.script.unwrap();
        assert!(resumed.checkpoint.is_none());
        let ScriptAction::Wait(resumed_calls) = resumed.action else {
            panic!("expected a new call")
        };
        assert_eq!(
            resumed_calls.iter().map(|call| call.id).collect::<Vec<_>>(),
            [3]
        );
        assert_eq!(
            resumed_calls[0].arguments,
            json!({"value":"third","before":1000,"after":2000})
        );

        let third = tool_result(Ok(resumed_calls[0].arguments.clone()));
        publish_settlement(&scope, &mut checkpoint, 3, 11, 3000, third).await;
        let resumed = tools.run(DispatchId([4; 16]), input.clone()).await;
        let oracle = cold.run(DispatchId([4; 16]), input.clone()).await;
        assert_eq!(encode(&resumed).unwrap(), encode(&oracle).unwrap());
        assert!(!resumed.is_error, "{}", resumed.result);
        assert!(
            matches!(resumed.script.unwrap().action, ScriptAction::Wait(calls) if calls.is_empty())
        );

        let denied = tool_error(Error::Denied("denied by approval".into()));
        publish_settlement(&scope, &mut checkpoint, 2, 12, 4000, denied).await;
        let finished = tools.run(DispatchId([5; 16]), input.clone()).await;
        let oracle = cold.run(DispatchId([5; 16]), input).await;
        assert_eq!(encode(&finished).unwrap(), encode(&oracle).unwrap());
        assert!(!finished.is_error, "{}", finished.result);
        assert_eq!(
            finished.result["return"],
            json!([
                "first",
                "third",
                "tool access denied: denied by approval",
                4000,
                "host_probe.read"
            ]),
        );
        assert!(matches!(
            finished.script.unwrap().action,
            ScriptAction::Complete
        ));
        assert!(tools.blobs.staged_blobs().is_empty());
        assert_eq!(services.script_residency().hot_steps.get(), 3);
        assert_eq!(cold_services.script_residency().hot_steps.get(), 0);
    }

    #[tokio::test]
    async fn execute_rejects_oversized_call_batches_without_staging_blobs() {
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let tools = RegisteredTools::new(&test_services(&temp, scope));
        for (code, expected) in [
            (
                "await Promise.all(Array.from({length:33}, () => tools.fs.read({path:'a'})));",
                "at most 32",
            ),
            (
                "await tools.fs.write({path:'a',content:'x'.repeat(48*1024)});",
                "durable payload budget",
            ),
        ] {
            let output = tools
                .run(
                    DispatchId([6; 16]),
                    test_input(Audience::Working, "execute", json!({"code":code})),
                )
                .await;
            assert!(output.is_error);
            assert!(
                output.result["error"].as_str().unwrap().contains(expected),
                "{}",
                output.result
            );
            assert!(matches!(
                output.script.unwrap().action,
                ScriptAction::Complete
            ));
            assert!(tools.blobs.staged_blobs().is_empty());
        }
    }

    #[tokio::test]
    async fn script_search_and_calls_share_the_bound_mcp_catalog() {
        struct Server;

        #[async_trait::async_trait(?Send)]
        impl McpClient for Server {
            async fn list_tools(&self) -> Result<Vec<mcp::McpTool>> {
                Ok(vec![mcp::McpTool {
                    name: "display.name".to_owned(),
                    description: "Format a display name".to_owned(),
                    input_schema: json!({"type": "object"}),
                    output_schema: None,
                }])
            }

            async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
                assert_eq!(name, "display.name");
                Ok(arguments)
            }

            async fn close(&self) {}
        }

        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let mut services =
            test_services(&temp, scope.clone()).with_mcp("format".into(), Rc::new(Server));
        services.bind_mcp_catalog().await.unwrap();
        let tools = RegisteredTools::new(&services);
        let input = test_input(
            Audience::Working,
            "execute",
            json!({"code":"const name = search('display name', 1)[0].name; const tool = name.split('.').reduce((object, part) => object[part], tools); return await tool({name});"}),
        );
        let output = tools.run(DispatchId([1; 16]), input).await;
        assert!(!output.is_error, "{}", output.result);
        let yielded = output.script.unwrap();
        let ScriptAction::Wait(calls) = yielded.action else {
            panic!("expected script call")
        };
        assert_eq!(calls[0].function, "format.display-name");
        assert_eq!(calls[0].arguments["name"], "format.display-name");
        let snapshot = scope.reader().snapshot().await.unwrap();
        let bytes = BlobStore::new(scope.reader().chunks(), snapshot.crypto())
            .read_range(
                &yielded.checkpoint.as_ref().unwrap().catalog,
                0,
                8 * 1024 * 1024,
            )
            .await
            .unwrap();
        let catalog: Vec<ToolDeclaration> = serde_json::from_slice(&bytes).unwrap();
        assert!(!catalog.iter().any(|tool| tool.name == "format.unlisted"));
    }

    #[test]
    fn explorer_cannot_use_mutations_or_alternate_invocation_paths() {
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let tools = RegisteredTools::new(&test_services(&temp, scope));
        for invocation in [Invocation::Direct, Invocation::Script] {
            for (name, arguments) in [
                ("fs.write", json!({"path":"a", "content":"b"})),
                ("fs.edit", json!({"path":"a", "old":"b", "new":"c"})),
                ("shell.process", json!({"action":"run", "command":"pwd"})),
                ("shell.terminal", json!({"action":"open"})),
                ("schedule.delete", json!({"id":"watch"})),
                (
                    "thread.spawn",
                    json!({"kind":"subagent", "title":"child", "handoff":{"narrative":"go"}}),
                ),
                ("thread.ask", json!({"prompt":"proceed?"})),
                ("artifact.create", json!({"title":"example"})),
                ("artifact.update", json!({"id":"artifact"})),
                ("view.close", json!({"id":"view"})),
                (
                    "memory.write",
                    json!({"id":"memo", "title":"memo", "body":"text"}),
                ),
                (
                    "thread.send",
                    json!({ "id":hex::encode([0;16]), "message":"text"}),
                ),
            ] {
                let mut input = test_input(Audience::Explorer, name, arguments);
                input.invocation = invocation;
                assert!(
                    tools.registrar.tool_for(&input).is_err(),
                    "{name} {invocation:?}"
                );
            }
            for (name, arguments) in [
                ("artifact.read", json!({"id":"artifact"})),
                ("fs.read", json!({"path":"a"})),
                ("view.read", json!({"id":"view"})),
                ("memory.read", json!({"id":"memo"})),
            ] {
                let mut input = test_input(Audience::Explorer, name, arguments);
                input.invocation = invocation;
                assert_eq!(
                    tools.registrar.tool_for(&input).is_ok(),
                    matches!(invocation, Invocation::Script) || name == "fs.read",
                    "{name} {invocation:?}"
                );
                input.writes = octoii_core::permissions::Writes::Anywhere;
                assert!(
                    tools.registrar.tool_for(&input).is_err(),
                    "{name} {invocation:?}"
                );
            }
        }
        let mut input = test_input(Audience::Root, "thread.read", json!({}));
        assert!(tools.registrar.tool_for(&input).is_err());
        input.invocation = Invocation::Script;
        assert!(tools.registrar.tool_for(&input).is_ok());
        input.call.name = "execute".into();
        assert!(tools.registrar.tool_for(&input).is_err());
    }

    #[tokio::test]
    async fn external_codemode_only_discovers_platform_tools() {
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let tools = RegisteredTools::new(&test_services(&temp, scope));
        let code = json!({"code":"return [typeof tools.fs, search('fs.'), typeof tools.thread.read, search('thread.read')[0].name];"});
        let mut input = test_input(Audience::Working, "execute", code);
        input.caller = ToolCaller::ExternalHarness;
        let output = tools.run(DispatchId([1; 16]), input).await;
        assert!(!output.is_error, "{}", output.result);
        assert_eq!(
            output.result["return"],
            json!(["undefined", [], "function", "thread.read"])
        );
    }

    #[tokio::test]
    async fn large_tool_results_are_durable_resources_instead_of_oversized_inline_values() {
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let tools = RegisteredTools::new(&test_services(&temp, scope.clone()));
        std::fs::write(temp.path().join("large.txt"), "x".repeat(100_000)).unwrap();
        let output = tools
            .run(
                DispatchId([31; 16]),
                test_input(Audience::Working, "fs.read", json!({"path":"large.txt"})),
            )
            .await;
        assert!(!output.is_error, "{}", output.result);
        assert!(serde_json::to_vec(&output).unwrap().len() < 48 * 1024);
        assert_eq!(output.result["resource"]["type"], "resource_link");
        let [ArtifactMutation::Put(manifest)] = output.artifacts.as_slice() else {
            panic!("expected one result artifact");
        };
        let file = &manifest.files["output.json"];
        let snapshot = scope.reader().snapshot().await.unwrap();
        let bytes = BlobStore::new(scope.reader().chunks(), snapshot.crypto())
            .read_range(&file.blob, 0, file.size as usize)
            .await
            .unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["text"].as_str().unwrap().len(), 100_000);
        assert_eq!(tools.blobs.staged_blobs().len(), 1);
    }

    #[tokio::test]
    async fn large_mcp_catalogues_use_a_frozen_blob_snapshot_for_script_replay() {
        struct CatalogServer;
        #[async_trait::async_trait(?Send)]
        impl McpClient for CatalogServer {
            async fn list_tools(&self) -> Result<Vec<mcp::McpTool>> {
                Ok((0..100)
                    .map(|i| mcp::McpTool {
                        name: format!("tool{i}"),
                        description: "catalogue description ".repeat(100),
                        input_schema: json!({"type":"object"}),
                        output_schema: None,
                    })
                    .collect())
            }
            async fn call(&self, _: &str, _: Value) -> Result<Value> {
                panic!("execute must yield before I/O")
            }

            async fn close(&self) {}
        }
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let mut services =
            test_services(&temp, scope.clone()).with_mcp("catalog".into(), Rc::new(CatalogServer));
        services.bind_mcp_catalog().await.unwrap();
        let tools = RegisteredTools::new(&services);
        let output = tools
            .run(
                DispatchId([32; 16]),
                test_input(
                    Audience::Working,
                    "execute",
                    json!({
                        "code":"text(search('tool9')); return await tools.catalog.tool9({});"
                    }),
                ),
            )
            .await;
        assert!(!output.is_error, "{}", output.result);
        let yielded = output.script.unwrap();
        assert!(serde_json::to_vec(&yielded.checkpoint).unwrap().len() < 4 * 1024);
        let ScriptAction::Wait(calls) = yielded.action else {
            panic!("expected script call")
        };
        assert_eq!(calls[0].function, "catalog.tool9");
        let snapshot = scope.reader().snapshot().await.unwrap();
        let bytes = BlobStore::new(scope.reader().chunks(), snapshot.crypto())
            .read_range(
                &yielded.checkpoint.as_ref().unwrap().catalog,
                0,
                8 * 1024 * 1024,
            )
            .await
            .unwrap();
        assert!(bytes.len() > 100 * 1024);
    }
}
