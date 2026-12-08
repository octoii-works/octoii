//! Typed document bridge for a native browser supplied by the application.

mod transport;

use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::Arc,
};

use octoii_core::{
    BlockKind, BlockRef,
    browser::{
        BrowserDiagnostic, BrowserError, BrowserLocation, BrowserOwner, BrowserProfile,
        BrowserTarget, PageState, PageView,
    },
};
use octoii_protocol::{
    browser::{BrowserCommand, BrowserCommandReply, BrowserPane},
    window::{MountedBlock, PaneRef, WindowError},
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use transport::{
    Action, BridgeCommand, BridgeReply, NativeUrl, Picked, RawDiagnostic, bad_reply, safe_label,
};

type Result<T> = std::result::Result<T, BrowserError>;

pub type BrowserFuture<T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'static>>;

#[derive(Clone, Default)]
pub struct NavigationState {
    pub address: Option<String>,
    pub title: String,
    pub loading: bool,
    pub human_veto: bool,
}

/// Native document details are private to the embedding browser. The adapter
/// must install the bootstrap at document start and enforce the navigation
/// predicate on every top-level navigation, including redirects and history.
pub struct BrowserMount {
    pane: PaneRef,
    config: BrowserPane,
    scope: NavigationScope,
    bootstrap: Zeroizing<String>,
}

impl BrowserMount {
    pub fn pane(&self) -> &PaneRef {
        &self.pane
    }

    pub fn configuration(&self) -> &BrowserPane {
        &self.config
    }

    pub fn allows_navigation(&self, address: &str) -> bool {
        self.scope.allows(address)
    }

    /// Install a trusted `__octoiiHostPostMessage(string)` function before the
    /// bootstrap. It may return a Promise. Deliver events only from the exact
    /// main-frame document connected to this mount.
    pub fn document_start_script(&self) -> &str {
        &self.bootstrap
    }
}

/// Context for one verified request to the immutable document entry point.
pub struct BrowserWireRequest {
    script: Zeroizing<String>,
    citation_id: Option<String>,
    cancel: Option<Zeroizing<String>>,
}

impl BrowserWireRequest {
    pub fn script(&self) -> &str {
        &self.script
    }

    /// If present, resolve with the JSON argument of the matching
    /// `octoii.browser.cite` event, rather than the immediate script reply.
    /// The transport subscribes before evaluating and cancels on drop.
    pub fn citation_id(&self) -> Option<&str> {
        self.citation_id.as_deref()
    }

    pub fn cancel_script(&self) -> Option<&str> {
        self.cancel.as_ref().map(|script| script.as_str())
    }
}

pub trait BrowserDocument: Send + Sync + 'static {
    fn navigation(&self) -> NavigationState;
    fn exchange(&self, request: BrowserWireRequest) -> BrowserFuture<String>;
    fn close(&self);
}

pub trait BrowserTransport: Send + Sync + 'static {
    /// A cancelled mount future must release its partially opened document.
    fn open(&self, mount: BrowserMount) -> BrowserFuture<Arc<dyn BrowserDocument>>;
}

#[derive(Clone)]
struct NavigationScope {
    origin: String,
    lease_path: Option<Zeroizing<String>>,
}

impl NavigationScope {
    fn new(config: &BrowserPane) -> Result<Self> {
        let resolved = NativeUrl::parse(&config.native_url)?;
        let lease_path = match &config.target {
            BrowserTarget::Url(url) => {
                if resolved.origin != NativeUrl::parse(url)?.origin {
                    return Err(BrowserError::ClientUnavailable);
                }
                None
            }
            BrowserTarget::HostPort { .. } => {
                let token = resolved
                    .url
                    .strip_prefix(&resolved.origin)
                    .and_then(|path| path.strip_prefix('/'))
                    .and_then(|path| path.split_once('/'))
                    .map(|(token, _)| token)
                    .filter(|token| {
                        token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                    .ok_or(BrowserError::ClientUnavailable)?;
                if !resolved.origin.starts_with("http://127.0.0.1:")
                    || config.profile != BrowserProfile::Ephemeral
                {
                    return Err(BrowserError::ClientUnavailable);
                }
                Some(Zeroizing::new(format!("/{token}/")))
            }
        };
        Ok(Self {
            origin: resolved.origin,
            lease_path,
        })
    }

    fn allows(&self, address: &str) -> bool {
        NativeUrl::parse(address).is_ok_and(|address| {
            address.origin == self.origin
                && self.lease_path.as_ref().is_none_or(|lease| {
                    address
                        .url
                        .strip_prefix(&self.origin)
                        .is_some_and(|path| path.starts_with(lease.as_str()))
                })
        })
    }

    fn project(&self, target: &BrowserTarget, address: Option<&str>) -> String {
        let address = address.filter(|address| self.allows(address));
        match target {
            BrowserTarget::HostPort { host, port, path } => {
                let resolved = address
                    .and_then(|address| address.strip_prefix(&self.origin))
                    .and_then(|rest| rest.strip_prefix(self.lease_path.as_ref()?.as_str()))
                    .map(|path| format!("/{path}"))
                    .unwrap_or_else(|| path.clone());
                format!("hostport://{host}:{port}{}", strip_suffix(&resolved))
            }
            BrowserTarget::Url(_) => address.map(strip_suffix).unwrap_or_default().to_owned(),
        }
    }
}

fn strip_suffix(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or_default()
}

fn validate_config(pane: &PaneRef, config: &BrowserPane) -> Result<NavigationScope> {
    if pane.kind != BlockKind::Browser(config.handle)
        || pane.block != BlockRef::for_kind(config.handle.session, &pane.kind)
        || pane.recorded.is_some()
        || matches!(config.created_by, BrowserOwner::Proc(owner) if owner != pane.owner)
        || config.controller != BrowserOwner::Human
            && (config.controller != config.created_by
                || config.profile != BrowserProfile::Ephemeral)
    {
        return Err(BrowserError::StaleElement);
    }
    config.target.validate()?;
    config.profile.validate(BrowserLocation::Client)?;
    if let Some(viewport) = config.viewport {
        viewport.validate()?;
        if viewport.color_scheme.is_some() {
            return Err(transport::unavailable(
                "native color scheme override is unavailable",
            ));
        }
    }
    NavigationScope::new(config)
}

pub(crate) fn validate_mount(block: &MountedBlock) -> std::result::Result<(), WindowError> {
    match (&block.pane.kind, &block.browser) {
        (BlockKind::Browser(_), Some(config)) => validate_config(&block.pane, config)
            .map(drop)
            .map_err(|_| WindowError::PaneChanged),
        (BlockKind::Browser(_), None) | (_, Some(_)) => Err(WindowError::PaneChanged),
        _ => Ok(()),
    }
}

struct Mounted {
    pane: PaneRef,
    config: BrowserPane,
    document: Arc<dyn BrowserDocument>,
    capability: Zeroizing<String>,
    scope: NavigationScope,
    human_veto: bool,
    page: Option<String>,
    next_request: u64,
    raw_cursor: u64,
    cursor: u64,
    diagnostics: VecDeque<BrowserDiagnostic>,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.document.close();
    }
}

pub struct BrowserBridge {
    transport: Arc<dyn BrowserTransport>,
    mounts: BTreeMap<BlockRef, Mounted>,
}

impl BrowserBridge {
    pub fn new(transport: Arc<dyn BrowserTransport>) -> Self {
        Self {
            transport,
            mounts: BTreeMap::new(),
        }
    }

    pub async fn mount(&mut self, pane: PaneRef, config: BrowserPane) -> Result<()> {
        let scope = validate_config(&pane, &config)?;
        if let Some(current) = self.mounts.get(&pane.block) {
            if current.pane != pane {
                return Err(BrowserError::StaleElement);
            }
            if current.config == config {
                return Ok(());
            }
            return self.update(&pane, config).await;
        }
        let mounted = self.open_document(pane.clone(), config, scope).await?;
        self.mounts.insert(pane.block, mounted);
        Ok(())
    }

    async fn open_document(
        &self,
        pane: PaneRef,
        config: BrowserPane,
        scope: NavigationScope,
    ) -> Result<Mounted> {
        let capability = Zeroizing::new(hex::encode(rand::random::<[u8; 16]>()));
        let bootstrap = Zeroizing::new(include_str!("bridge.js").replace(
            "__OCTOII_BROWSER_CAPABILITY__",
            &serde_json::json!(capability.as_str()).to_string(),
        ));
        let document = self
            .transport
            .open(BrowserMount {
                pane: pane.clone(),
                config: config.clone(),
                scope: scope.clone(),
                bootstrap,
            })
            .await?;
        Ok(Mounted {
            pane,
            config,
            document,
            capability,
            scope,
            human_veto: false,
            page: None,
            next_request: 0,
            raw_cursor: 0,
            cursor: 0,
            diagnostics: VecDeque::new(),
        })
    }

    pub(crate) fn retain<'a>(&mut self, visible: impl Iterator<Item = &'a PaneRef>) {
        let visible: Vec<_> = visible.collect();
        self.mounts
            .retain(|_, mounted| visible.contains(&&mounted.pane));
    }

    pub async fn command(
        &mut self,
        pane: &PaneRef,
        command: BrowserCommand,
    ) -> Result<BrowserCommandReply> {
        match command {
            BrowserCommand::Update(config) => {
                self.update(pane, config).await?;
                Ok(BrowserCommandReply::Ack)
            }
            BrowserCommand::Close { revision, human } => {
                self.current(pane)?.authorize_revision(revision, human)?;
                self.mounts.remove(&pane.block);
                Ok(BrowserCommandReply::Ack)
            }
            command => self.current(pane)?.command(command).await,
        }
    }

    fn current(&mut self, pane: &PaneRef) -> Result<&mut Mounted> {
        self.mounts
            .get_mut(&pane.block)
            .filter(|mounted| mounted.pane == *pane)
            .ok_or(BrowserError::UnknownHandle)
    }

    async fn update(&mut self, pane: &PaneRef, config: BrowserPane) -> Result<()> {
        let scope = validate_config(pane, &config)?;
        let current = self.current(pane)?;
        if current.config.created_by != config.created_by
            || current.config.revision.checked_add(1) != Some(config.revision)
        {
            return Err(BrowserError::StaleElement);
        }
        let remount = current.config.native_url != config.native_url
            || current.config.profile != config.profile
            || current.config.viewport != config.viewport;
        if remount && current.human_controlled() && config.controller != BrowserOwner::Human {
            return Err(BrowserError::HumanControlled);
        }
        if remount {
            let cursor = current.cursor;
            let diagnostics = current.diagnostics.clone();
            let mut next = self.open_document(pane.clone(), config, scope).await?;
            next.cursor = cursor;
            next.diagnostics = diagnostics;
            self.mounts.insert(pane.block, next);
        } else {
            let released = current.config.controller == BrowserOwner::Human
                && config.controller != BrowserOwner::Human;
            if released {
                current
                    .exchange(BridgeCommand::Control { human: false }, None)
                    .await?;
            }
            if released || config.controller == BrowserOwner::Human {
                current.human_veto = false;
            }
            current.config = config;
        }
        Ok(())
    }
}

impl Mounted {
    fn human_controlled(&self) -> bool {
        self.human_veto
            || self.document.navigation().human_veto
            || self.config.controller == BrowserOwner::Human
            || self.config.profile != BrowserProfile::Ephemeral
    }

    fn authorize_revision(&self, revision: u64, human: bool) -> Result<()> {
        if revision != self.config.revision {
            return Err(BrowserError::StaleElement);
        }
        if !human && (self.human_controlled() || self.config.controller != self.config.created_by) {
            return Err(BrowserError::HumanControlled);
        }
        Ok(())
    }

    fn ready(&self) -> Result<()> {
        let navigation = self.document.navigation();
        if navigation.loading
            || !navigation
                .address
                .as_deref()
                .is_some_and(|url| self.scope.allows(url))
        {
            return Err(BrowserError::ClientUnavailable);
        }
        Ok(())
    }

    async fn command(&mut self, command: BrowserCommand) -> Result<BrowserCommandReply> {
        match command {
            BrowserCommand::Inspect { after } => {
                let mut elements = Vec::new();
                if !self.document.navigation().loading {
                    self.ready()?;
                    let mut reply = self.exchange(BridgeCommand::Inspect, None).await?;
                    self.ready()?;
                    elements = reply.take_elements()?;
                }
                Ok(BrowserCommandReply::View(Box::new(PageView {
                    state: self.state(),
                    elements,
                    diagnostics: self
                        .diagnostics
                        .iter()
                        .filter(|item| after.is_none_or(|seq| item.seq > seq))
                        .cloned()
                        .collect(),
                    cursor: self.cursor,
                    screenshot: None,
                })))
            }
            BrowserCommand::Act {
                op,
                revision,
                human,
            } => {
                self.authorize_revision(revision, human)?;
                self.ready()?;
                let operation = Action::checked(op, &self.scope.origin)?;
                if let Action::Navigate { url } = &operation
                    && !self.scope.allows(url)
                {
                    return Err(BrowserError::ClientUnavailable);
                }
                self.act(human, operation).await
            }
            BrowserCommand::Upload {
                revision,
                human,
                reference,
                files,
            } => {
                if !human || self.scope.lease_path.is_some() {
                    return Err(BrowserError::HumanControlled);
                }
                self.authorize_revision(revision, human)?;
                self.ready()?;
                self.act(human, Action::upload(reference, files)?).await
            }
            BrowserCommand::Cite => self.cite().await.map(BrowserCommandReply::Cited),
            _ => unreachable!("mount updates are handled before document commands"),
        }
    }

    async fn act(&mut self, human: bool, operation: Action) -> Result<BrowserCommandReply> {
        self.human_veto |= human;
        self.exchange(BridgeCommand::Act { human, operation }, None)
            .await?;
        if !human && self.human_controlled() {
            return Err(BrowserError::HumanControlled);
        }
        Ok(BrowserCommandReply::State(self.state()))
    }

    async fn cite(&mut self) -> Result<octoii_protocol::browser::BrowserCitation> {
        self.ready()?;
        self.human_veto = true;
        // Bind the pick to the currently verified document as well as this request.
        self.exchange(BridgeCommand::Inspect, None).await?;
        self.next_request = self
            .next_request
            .checked_add(1)
            .ok_or(BrowserError::ClientUnavailable)?;
        let id = self.next_request.to_string();
        let request = self.wire(BridgeCommand::Cite { id: id.clone() }, Some(id.clone()))?;
        let raw = self.document.exchange(request).await?;
        if raw.len() > 64 * 1024 {
            return Err(bad_reply());
        }
        let event: Picked = serde_json::from_str(&raw).map_err(|_| bad_reply())?;
        if !bool::from(
            self.capability
                .as_bytes()
                .ct_eq(event.capability.as_bytes()),
        ) || event.id != id
            || self.page.as_deref() != Some(event.page.as_str())
        {
            return Err(BrowserError::StaleElement);
        }
        self.ready()?;
        let mut citation = event.citation()?;
        self.ingest(&event.page, &event.diagnostics)?;
        citation.diagnostics = self.diagnostics.iter().rev().take(5).cloned().collect();
        citation.diagnostics.reverse();
        Ok(citation)
    }

    fn wire(
        &self,
        command: BridgeCommand,
        citation_id: Option<String>,
    ) -> Result<BrowserWireRequest> {
        let cancel = citation_id
            .as_ref()
            .map(|_| self.script(BridgeCommand::CancelCite))
            .transpose()?;
        let script = self.script(command)?;
        Ok(BrowserWireRequest {
            script,
            citation_id,
            cancel,
        })
    }

    fn script(&self, command: BridgeCommand) -> Result<Zeroizing<String>> {
        let args = Zeroizing::new(serde_json::to_string(&command).map_err(|_| bad_reply())?);
        let script = Zeroizing::new(format!(
            "window.__octoiiBrowserDispatch({}, {})",
            serde_json::json!(self.capability.as_str()),
            args.as_str()
        ));
        Ok(script)
    }

    async fn exchange(
        &mut self,
        command: BridgeCommand,
        citation_id: Option<String>,
    ) -> Result<BridgeReply> {
        let raw = self
            .document
            .exchange(self.wire(command, citation_id)?)
            .await?;
        if raw.len() > 256 * 1024 {
            return Err(bad_reply());
        }
        let reply: BridgeReply = serde_json::from_str(&raw).map_err(|_| bad_reply())?;
        self.ingest(reply.success()?, &reply.diagnostics)?;
        Ok(reply)
    }

    fn ingest(&mut self, page: &str, diagnostics: &[RawDiagnostic]) -> Result<()> {
        if !transport::valid_page(page)
            || diagnostics.len() > transport::MAX_DIAGNOSTICS
            || diagnostics.first().is_some_and(|row| row.seq == 0)
            || diagnostics
                .windows(2)
                .any(|pair| pair[0].seq >= pair[1].seq)
        {
            return Err(bad_reply());
        }
        let same_page = self.page.as_deref() == Some(page);
        let after = if same_page { self.raw_cursor } else { 0 };
        let new = diagnostics
            .iter()
            .filter(|row| row.seq > after)
            .map(|row| Ok((row.seq, row.kind, row.message()?)))
            .collect::<Result<Vec<_>>>()?;
        if !same_page {
            self.page = Some(page.into());
            self.raw_cursor = 0;
        }
        for (sequence, kind, message) in new {
            self.raw_cursor = sequence;
            self.cursor = self.cursor.saturating_add(1);
            if self.diagnostics.len() == transport::MAX_DIAGNOSTICS {
                self.diagnostics.pop_front();
            }
            self.diagnostics.push_back(BrowserDiagnostic {
                seq: self.cursor,
                kind,
                message,
            });
        }
        Ok(())
    }

    fn state(&self) -> PageState {
        let nav = self.document.navigation();
        PageState {
            url: self
                .scope
                .project(&self.config.target, nav.address.as_deref()),
            title: safe_label(&nav.title),
            loading: nav.loading,
            evaluation: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{
        HostId, ProcId, ProcInstance, SessionId,
        browser::{BrowserHandle, BrowserOp},
    };
    use octoii_protocol::storage::{VolumeCursor, VolumeId};
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    struct FixtureTransport(Arc<Document>);

    impl BrowserTransport for FixtureTransport {
        fn open(&self, mount: BrowserMount) -> BrowserFuture<Arc<dyn BrowserDocument>> {
            let document = self.0.clone();
            assert!(mount.allows_navigation(&mount.configuration().native_url));
            *document.address.lock().unwrap() = mount.configuration().native_url.clone();
            assert!(
                mount
                    .document_start_script()
                    .contains("__octoiiBrowserDispatch")
            );
            Box::pin(async move { Ok(document as Arc<dyn BrowserDocument>) })
        }
    }

    #[derive(Default)]
    struct Document {
        address: Mutex<String>,
        calls: AtomicUsize,
        closed: AtomicUsize,
    }

    impl BrowserDocument for Document {
        fn navigation(&self) -> NavigationState {
            NavigationState {
                address: Some(self.address.lock().unwrap().clone()),
                title: "fixture".into(),
                ..NavigationState::default()
            }
        }

        fn exchange(&self, request: BrowserWireRequest) -> BrowserFuture<String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            assert!(request.script().contains("window.__octoiiBrowserDispatch("));
            assert!(request.script().contains("\"kind\":\"inspect\""));
            Box::pin(async {
                Ok(r#"{"ok":true,"page":"1-2","elements":[],"diagnostics":[]}"#.into())
            })
        }

        fn close(&self) {
            self.closed.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn bridge_fences_navigation_revision_and_upload_at_its_exact_mount() {
        let doc = Arc::new(Document::default());
        let mut bridge = BrowserBridge::new(Arc::new(FixtureTransport(doc.clone())));
        let session = SessionId([2; 16]);
        let owner = ProcInstance {
            proc_id: ProcId([1; 16]),
            instance_gen: 3,
        };
        let handle = BrowserHandle {
            session,
            id: [4; 16],
        };
        let kind = BlockKind::Browser(handle);
        let pane = PaneRef {
            block: BlockRef::for_kind(session, &kind),
            kind,
            owner,
            recorded: None,
            source_cursor: VolumeCursor::new(VolumeId([8; 16]), 1, 0, 1, [5; 32]),
        };
        let token = "af".repeat(32);
        let config = BrowserPane {
            handle,
            target: BrowserTarget::HostPort {
                host: HostId([6; 32]),
                port: 8080,
                path: "/path".into(),
            },
            native_url: format!("http://127.0.0.1:42000/{token}/path?key=private"),
            profile: BrowserProfile::Ephemeral,
            viewport: None,
            created_by: BrowserOwner::Proc(owner),
            controller: BrowserOwner::Proc(owner),
            revision: 1,
            capture: false,
        };
        bridge.mount(pane.clone(), config.clone()).await.unwrap();
        let BrowserCommandReply::View(view) = bridge
            .command(&pane, BrowserCommand::Inspect { after: None })
            .await
            .unwrap()
        else {
            panic!("expected page projection");
        };
        assert!(view.state.url.ends_with("/path"));
        assert!(!view.state.url.contains(&token));
        assert!(!view.state.url.contains("private"));
        assert_eq!(doc.calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            bridge
                .command(
                    &pane,
                    BrowserCommand::Act {
                        op: BrowserOp::Reload,
                        revision: 0,
                        human: false,
                    }
                )
                .await,
            Err(BrowserError::StaleElement)
        );
        assert_eq!(
            bridge
                .command(
                    &pane,
                    BrowserCommand::Upload {
                        revision: 1,
                        human: true,
                        reference: "d1-2-1".into(),
                        files: Vec::new(),
                    }
                )
                .await,
            Err(BrowserError::HumanControlled)
        );
        *doc.address.lock().unwrap() = "http://127.0.0.1:42000/other/path".into();
        assert_eq!(
            bridge
                .command(&pane, BrowserCommand::Inspect { after: None })
                .await,
            Err(BrowserError::ClientUnavailable)
        );
        assert_eq!(doc.calls.load(Ordering::Relaxed), 1);
        bridge
            .command(
                &pane,
                BrowserCommand::Close {
                    revision: 1,
                    human: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(doc.closed.load(Ordering::Relaxed), 1);
    }
}
