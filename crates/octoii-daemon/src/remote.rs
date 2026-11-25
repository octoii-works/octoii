use std::fs;
use std::io::{self, BufReader, ErrorKind};
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use octoii_core::catalog::WorkspaceSpec;
use octoii_edge::rustls::{
    ClientConfig, RootCertStore, ServerConfig, crypto,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
    server::WebPkiClientVerifier,
    version,
};
use octoii_edge::{RemoteExecServer, RemoteExecutor};
use serde::{Deserialize, Serialize};
use siphon_sandbox::SandboxError;
use siphon_store::DeviceId;
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use crate::{Error, LocalProfile, Result, sandbox};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteClientConfig {
    pub address: SocketAddr,
    pub server_name: String,
    pub server_ca: PathBuf,
    pub certificate: PathBuf,
    pub key: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBinding {
    workspace: String,
    #[serde(with = "octoii_core::schema::device_id")]
    host: DeviceId,
    root: PathBuf,
    endpoint: RemoteClientConfig,
}

pub(crate) struct RemoteWorkspace {
    endpoint: Option<RemoteEndpoint>,
    connection: Mutex<Option<RemoteExecutor>>,
}

struct RemoteEndpoint {
    address: SocketAddr,
    name: ServerName<'static>,
    tls: Arc<ClientConfig>,
}

impl RemoteClientConfig {
    fn endpoint(&self) -> io::Result<RemoteEndpoint> {
        let name = ServerName::try_from(self.server_name.clone()).map_err(io::Error::other)?;
        let tls = ClientConfig::builder_with_provider(Arc::new(crypto::ring::default_provider()))
            .with_protocol_versions(&[&version::TLS13])
            .map_err(io::Error::other)?
            .with_root_certificates(roots(&self.server_ca)?)
            .with_client_auth_cert(certificates(&self.certificate)?, private_key(&self.key)?)
            .map_err(io::Error::other)?;
        Ok(RemoteEndpoint {
            address: self.address,
            name,
            tls: Arc::new(tls),
        })
    }
}

impl LocalProfile {
    /// Bind a workspace to credentials chosen for its registered host on this node.
    pub async fn set_remote_workspace(
        &self,
        workspace_id: &str,
        mut endpoint: RemoteClientConfig,
    ) -> Result<()> {
        let workspace = self.workspace(workspace_id).await?;
        if workspace.host_device_id == self.device_id() {
            return Err(Error::LocalWorkspace(workspace.id));
        }
        self.require_workspace_host(&workspace)?;
        let root = remote_workspace_root(&workspace)?;
        endpoint.server_ca = endpoint.server_ca.canonicalize()?;
        endpoint.certificate = endpoint.certificate.canonicalize()?;
        endpoint.key = endpoint.key.canonicalize()?;
        endpoint.endpoint()?;
        let directory = self.directory().join("remote");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&directory)?;
        let binding = WorkspaceBinding {
            workspace: workspace.id,
            host: workspace.host_device_id,
            root,
            endpoint,
        };
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        serde_json::to_writer(&mut file, &binding)?;
        file.as_file().sync_all()?;
        file.persist(binding_path(&directory, &binding.workspace))
            .map_err(|error| error.error)?;
        fs::File::open(directory)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn remote_workspace(&self, workspace: &WorkspaceSpec) -> Result<RemoteWorkspace> {
        let file = binding_path(&self.directory().join("remote"), &workspace.id);
        let endpoint = match fs::File::open(file) {
            Ok(file) => {
                let binding: WorkspaceBinding = serde_json::from_reader(BufReader::new(file))?;
                if binding.workspace != workspace.id
                    || binding.host != workspace.host_device_id
                    || binding.root != Path::new(&workspace.root_path)
                {
                    return Err(Error::WorkspaceBindingChanged(workspace.id.clone()));
                }
                self.require_workspace_host(workspace)?;
                Some(binding.endpoint.endpoint()?)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        Ok(RemoteWorkspace {
            endpoint,
            connection: Mutex::new(None),
        })
    }

    pub(crate) fn require_workspace_host(&self, workspace: &WorkspaceSpec) -> Result<()> {
        if !self
            .roster(self.catalog().id())?
            .devices
            .contains_key(&workspace.host_device_id)
        {
            return Err(Error::UnauthorizedWorkspaceHost(hex::encode(
                workspace.host_device_id.0,
            )));
        }
        Ok(())
    }
}

impl RemoteWorkspace {
    pub(crate) fn configured(&self) -> bool {
        self.endpoint.is_some()
    }

    pub(crate) async fn connect(&self) -> siphon_sandbox::Result<RemoteExecutor> {
        let endpoint = self.endpoint.as_ref().ok_or(SandboxError::Unsupported(
            "workspace has no RemoteExec connection configured",
        ))?;
        let mut connection = self.connection.lock().await;
        if let Some(client) = &*connection
            && client.is_connected()
        {
            return Ok(client.clone());
        }
        let client = RemoteExecutor::connect(
            endpoint.address,
            endpoint.name.clone(),
            Arc::clone(&endpoint.tls),
        )
        .await?;
        *connection = Some(client.clone());
        Ok(client)
    }
}

fn binding_path(directory: &Path, workspace: &str) -> PathBuf {
    directory.join(blake3::hash(workspace.as_bytes()).to_hex().as_str())
}

pub(crate) fn remote_workspace_root(workspace: &WorkspaceSpec) -> Result<PathBuf> {
    let path = PathBuf::from(&workspace.root_path);
    if !path.is_absolute()
        || path == Path::new("/")
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(Error::InvalidWorkspace);
    }
    Ok(path)
}

pub struct RemoteExecConfig {
    pub listen: SocketAddr,
    pub workspace_id: String,
    pub server_certificate: PathBuf,
    pub server_key: PathBuf,
    pub client_ca: PathBuf,
}

impl RemoteExecConfig {
    pub async fn serve(&self, profile: &LocalProfile) -> Result<()> {
        let workspace = profile.workspace_root(&self.workspace_id).await?;
        let server = RemoteExecServer::new(sandbox::executor(Some(&workspace))?, self.tls()?);
        let listener = TcpListener::bind(self.listen).await?;
        server.serve(listener).await?;
        Ok(())
    }

    fn tls(&self) -> Result<ServerConfig> {
        let provider = Arc::new(crypto::ring::default_provider());
        let clients = WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots(&self.client_ca)?),
            Arc::clone(&provider),
        )
        .build()
        .map_err(io::Error::other)?;
        let config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&version::TLS13])
            .map_err(io::Error::other)?
            .with_client_cert_verifier(clients)
            .with_single_cert(
                certificates(&self.server_certificate)?,
                private_key(&self.server_key)?,
            )
            .map_err(io::Error::other)?;
        Ok(config)
    }
}

fn roots(path: &Path) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for certificate in certificates(path)? {
        roots.add(certificate).map_err(io::Error::other)?;
    }
    if roots.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "missing RemoteExec trust certificate",
        ));
    }
    Ok(roots)
}

fn certificates(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    rustls_pemfile::certs(&mut open(path)?).collect()
}

fn private_key(path: &Path) -> io::Result<PrivateKeyDer<'static>> {
    rustls_pemfile::private_key(&mut open(path)?)?
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "missing RemoteExec private key"))
}

fn open(path: &Path) -> io::Result<BufReader<std::fs::File>> {
    Ok(BufReader::new(std::fs::File::open(path)?))
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU8, Ordering};

    use axum::{Router, routing::post};
    use bytes::Bytes;
    use octoii_core::agent::{
        ApprovalDecision, ApprovalResolution, InboxItem, MessagePart, ThreadEvent, UserMessage,
    };
    use octoii_core::catalog::{ProviderConfig, ProviderProtocol};
    use octoii_core::llm::OpenAiApi;
    use octoii_edge::{EdgeSyncClient, SyncHubHandler, serve_sync_tcp};
    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    };
    use serde_json::{Value, json};
    use siphon_sandbox::{
        CommandSpec, Executor, GrepMatch, LocalExecutor, LocalProcess, LocalPty, PtySize,
    };
    use siphon_store::{MemStore, PersonalVerifier};

    use super::*;
    use crate::{ChatOutcome, NewThread, Node, NodeConfig};

    const READ: u8 = 1 << 0;
    const WRITE: u8 = 1 << 1;
    const SHELL: u8 = 1 << 2;

    struct ObservedExecutor {
        inner: LocalExecutor,
        operations: Arc<AtomicU8>,
    }

    impl Executor for ObservedExecutor {
        type Process = LocalProcess;
        type Pty = LocalPty;

        async fn spawn_cmd(&self, command: CommandSpec) -> siphon_sandbox::Result<Self::Process> {
            self.operations.fetch_or(SHELL, Ordering::Relaxed);
            self.inner.spawn_cmd(command).await
        }

        async fn open_pty(
            &self,
            command: CommandSpec,
            size: PtySize,
        ) -> siphon_sandbox::Result<Self::Pty> {
            self.inner.open_pty(command, size).await
        }

        async fn read_file(&self, path: &Path) -> siphon_sandbox::Result<Bytes> {
            self.operations.fetch_or(READ, Ordering::Relaxed);
            self.inner.read_file(path).await
        }

        async fn write_file(&self, path: &Path, bytes: &[u8]) -> siphon_sandbox::Result<()> {
            self.operations.fetch_or(WRITE, Ordering::Relaxed);
            self.inner.write_file(path, bytes).await
        }

        async fn glob(&self, root: &Path, pattern: &str) -> siphon_sandbox::Result<Vec<PathBuf>> {
            self.inner.glob(root, pattern).await
        }

        async fn grep(&self, root: &Path, needle: &[u8]) -> siphon_sandbox::Result<Vec<GrepMatch>> {
            self.inner.grep(root, needle).await
        }
    }

    struct Credentials {
        ca: PathBuf,
        server_cert: PathBuf,
        server_key: PathBuf,
        client_cert: PathBuf,
        client_key: PathBuf,
    }

    impl Credentials {
        fn generate(directory: &Path) -> Self {
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let key = KeyPair::generate().unwrap();
            let ca = params.self_signed(&key).unwrap();
            let issuer = Issuer::new(params, key);
            let save = |name: &str, contents: String| {
                let path = directory.join(name);
                fs::write(&path, contents).unwrap();
                path
            };
            let issue = |side: &str, purpose| {
                let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
                params.extended_key_usages = vec![purpose];
                let key = KeyPair::generate().unwrap();
                let certificate = params.signed_by(&key, &issuer).unwrap();
                (
                    save(&format!("{side}.pem"), certificate.pem()),
                    save(&format!("{side}-key.pem"), key.serialize_pem()),
                )
            };
            let (server_cert, server_key) = issue("server", ExtendedKeyUsagePurpose::ServerAuth);
            let (client_cert, client_key) = issue("client", ExtendedKeyUsagePurpose::ClientAuth);
            Self {
                ca: save("ca.pem", ca.pem()),
                server_cert,
                server_key,
                client_cert,
                client_key,
            }
        }
    }

    async fn mock_completion(
        axum::Json(body): axum::Json<Value>,
    ) -> impl axum::response::IntoResponse {
        let continued = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["type"] == "function_call_output");
        let function = |name, arguments: Value| {
            json!({
                "type": "function_call", "name": name, "call_id": name, "arguments": arguments.to_string(),
            })
        };
        let main = if continued {
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Finished\"}\n\n".to_owned()
        } else {
            String::new()
        };
        let output = if continued {
            vec![]
        } else {
            vec![
                function("read", json!({"path": "origin.txt"})),
                function(
                    "write",
                    json!({"path": "remote-write.txt", "content": "from remote write"}),
                ),
                function(
                    "shell",
                    json!({"action": "run", "command": "if /bin/cat ../outside.txt > denied.txt 2>&1; then exit 1; fi; printf 'from remote shell' > remote-shell.txt"}),
                ),
            ]
        };
        let event = json!({"type": "response.completed", "response": {"output": output}});
        (
            [("content-type", "text/event-stream")],
            format!("{main}data: {event}\n\n"),
        )
    }

    #[tokio::test]
    async fn agent_dispatches_workspace_read_write_and_shell_over_mutual_tls() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("workspace");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("origin.txt"), "host workspace content").unwrap();
        fs::write(root.join("outside.txt"), "outside sentinel").unwrap();
        let credentials = Credentials::generate(&root);
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", provider.local_addr().unwrap());

        let mut host = LocalProfile::init(&root.join("host")).await.unwrap();
        let thread = host
            .create_thread(NewThread {
                title: "remote effect route".into(),
                model: "fixture:test".into(),
                workspace: Some(work.clone()),
            })
            .await
            .unwrap();
        let workspace_id = thread.workspace_id.as_deref().unwrap();
        host.set_provider(
            "fixture",
            &ProviderConfig {
                endpoint,
                secret: "fixture-key".into(),
                protocol: ProviderProtocol::OpenAi(OpenAiApi::Responses),
            },
        )
        .await
        .unwrap();
        host.set_secret("fixture-key", "fixture-only".into())
            .await
            .unwrap();
        let coordinator = root.join("coordinator");
        let request = LocalProfile::device_request(&coordinator, "coordinator".into()).unwrap();
        let grant = host.add_device(&request).await.unwrap();
        let client = LocalProfile::join(&coordinator, grant, host.authority_id())
            .await
            .unwrap();

        let mut verifier = PersonalVerifier::new(
            ed25519_dalek::VerifyingKey::from_bytes(&host.authority_id().0).unwrap(),
        );
        for roster in host.current_rosters().unwrap() {
            verifier.install_roster(roster).unwrap();
        }
        let hub = SyncHubHandler::new(MemStore::new(), verifier);
        let hub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_client = EdgeSyncClient::tcp(hub_listener.local_addr().unwrap());

        let remote = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = remote.local_addr().unwrap();
        let host_remote = RemoteExecConfig {
            listen: address,
            workspace_id: workspace_id.into(),
            server_certificate: credentials.server_cert,
            server_key: credentials.server_key,
            client_ca: credentials.ca.clone(),
        };
        let operations = Arc::new(AtomicU8::new(0));
        let executor = ObservedExecutor {
            inner: sandbox::executor(Some(&work)).unwrap(),
            operations: Arc::clone(&operations),
        };
        let server = RemoteExecServer::new(executor, host_remote.tls().unwrap());

        let exercise = async {
            host.sync(&hub_client).await.unwrap();
            client.sync(&hub_client).await.unwrap();
            client
                .set_remote_workspace(
                    workspace_id,
                    RemoteClientConfig {
                        address,
                        server_name: "localhost".into(),
                        server_ca: credentials.ca,
                        certificate: credentials.client_cert,
                        key: credentials.client_key,
                    },
                )
                .await
                .unwrap();

            let device = client.device_id();
            let node = Rc::new(Node::new(client, NodeConfig::default()).with_hub(hub_client));
            let chat = node.open_chat(&thread.id).await.unwrap();
            let mut session = Box::pin(node.chat_session(&chat)).await.unwrap();
            let first = Box::pin(session.submit(InboxItem::SubmitMessage(UserMessage {
                parts: vec![MessagePart::Text(
                    "Read, then modify the remote workspace.".into(),
                )],
                active_view: None,
                sender_device: device,
            })))
            .await
            .unwrap();
            let ChatOutcome::Complete(first) = first else {
                panic!("provider was not configured")
            };
            let approval = first
                .iter()
                .find_map(|(_, event)| match event {
                    ThreadEvent::ApprovalRequested(request) => Some(request.id.clone()),
                    _ => None,
                })
                .unwrap();
            assert!(first.iter().any(|(_, event)| matches!(event,
            ThreadEvent::ToolResult { tool_name, output, is_error: false, .. }
              if tool_name == "read" && output["text"] == "host workspace content")));
            assert_eq!(operations.load(Ordering::Relaxed), READ);
            assert!(!work.join("remote-write.txt").exists());
            assert!(!work.join("remote-shell.txt").exists());

            let next = Box::pin(
                session.submit(InboxItem::ResolveApproval(ApprovalResolution {
                    id: approval,
                    decision: ApprovalDecision::Approve,
                    answer: None,
                })),
            )
            .await
            .unwrap();
            let ChatOutcome::Complete(next) = next else {
                panic!("approval was queued")
            };
            for expected in ["write", "shell"] {
                assert!(next.iter().any(|(_, event)| matches!(event,
                ThreadEvent::ToolResult { tool_name, is_error: false, .. } if tool_name == expected)),
                "{expected} did not complete: {next:?}");
            }
            assert_eq!(operations.load(Ordering::Relaxed), READ | WRITE | SHELL);
            assert!(
                next.iter().any(|(_, event)| matches!(event,
               ThreadEvent::ToolResult { tool_name, output, is_error: false, .. }
                  if tool_name == "shell" && output["code"] == 0)),
                "shell did not exit successfully: {next:?}"
            );
            assert_eq!(
                fs::read_to_string(work.join("remote-write.txt")).unwrap(),
                "from remote write"
            );
            assert_eq!(
                fs::read_to_string(work.join("remote-shell.txt")).unwrap(),
                "from remote shell"
            );
            assert!(
                !fs::read_to_string(work.join("denied.txt"))
                    .unwrap()
                    .contains("outside sentinel")
            );
        };
        tokio::select! {
            result = Box::pin(serve_sync_tcp(hub_listener, &hub)) => panic!("sync hub stopped: {result:?}"),
            result = server.serve(remote) => panic!("RemoteExec server stopped: {result:?}"),
            result = axum::serve(provider, Router::new().route("/responses", post(mock_completion))) => panic!("mock provider stopped: {result:?}"),
            _ = Box::pin(exercise) => {},
        }
    }
}
