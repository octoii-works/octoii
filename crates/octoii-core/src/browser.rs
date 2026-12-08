//! Portable browser requests and the page projection shared by CLI and native clients.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{HostId, ProcInstance, SessionId};

const URL_LIMIT: usize = 4096;
const INPUT_LIMIT: usize = 16 * 1024;
const PATH_LIMIT: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct BrowserHandle {
    pub session: SessionId,
    pub id: [u8; 16],
}

impl fmt::Display for BrowserHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.session, hex::encode(self.id))
    }
}

impl FromStr for BrowserHandle {
    type Err = hex::FromHexError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (session, id) = value
            .split_once('/')
            .ok_or(hex::FromHexError::InvalidStringLength)?;
        let mut bytes = [0; 16];
        hex::decode_to_slice(id, &mut bytes)?;
        Ok(Self {
            session: session.parse()?,
            id: bytes,
        })
    }
}

impl BrowserHandle {
    /// Bind an approval request to this handle and the exact expression bytes.
    pub fn eval_digest(&self, expression: &str) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/browser/eval");
        hash.update(&self.session.0);
        hash.update(&self.id);
        hash.update(expression.as_bytes());
        *hash.finalize().as_bytes()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserLocation {
    Host(HostId),
    Client,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserProfile {
    #[default]
    Ephemeral,
    Persistent(String),
}

impl BrowserProfile {
    pub fn validate(&self, location: BrowserLocation) -> Result<(), BrowserError> {
        let Self::Persistent(name) = self else {
            return Ok(());
        };
        if location != BrowserLocation::Client {
            return Err(invalid("persistent profiles are available on Client pages"));
        }
        if !(1..=32).contains(&name.len())
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name.bytes().all(name_byte)
        {
            return Err(invalid("invalid browser profile name"));
        }
        Ok(())
    }
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserTarget {
    Url(String),
    HostPort {
        host: HostId,
        port: u16,
        path: String,
    },
}

impl fmt::Debug for BrowserTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(_) => f.write_str("Url(<redacted>)"),
            Self::HostPort { host, port, .. } => f
                .debug_struct("HostPort")
                .field("host", host)
                .field("port", port)
                .finish_non_exhaustive(),
        }
    }
}

impl BrowserTarget {
    pub fn validate(&self) -> Result<(), BrowserError> {
        match self {
            Self::Url(url) => normalize_http_url(url).map(|_| ()),
            Self::HostPort { port, path, .. } if *port != 0 => validate_host_port_path(path),
            Self::HostPort { .. } => Err(invalid("browser port must be nonzero")),
        }
    }
}

/// Normalize an explicit HTTP(S) URL. User information and ambiguous authorities
/// are rejected before the navigation reaches a platform engine.
pub fn normalize_http_url(value: &str) -> Result<String, BrowserError> {
    let invalid_url = || invalid("browser URL must be an HTTP(S) address without credentials");
    if value.len() > URL_LIMIT
        || value.contains(|c: char| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(invalid_url());
    }
    let (scheme, rest) = value.split_once("://").ok_or_else(invalid_url)?;
    let authority = rest.split(['/', '?', '#']).next().ok_or_else(invalid_url)?;
    if (!scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http"))
        || authority.is_empty()
        || authority.contains('@')
    {
        return Err(invalid_url());
    }
    let url = url::Url::parse(value).map_err(|_| invalid_url())?;
    if !url.has_host() || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid_url());
    }
    let url = url.to_string();
    if url.len() > URL_LIMIT {
        return Err(invalid_url());
    }
    Ok(url)
}

/// Require a root-relative HTTP path before a host adds its own base URL.
pub fn validate_host_port_path(value: &str) -> Result<(), BrowserError> {
    let invalid_path =
        || invalid("browser HostPort path must be a bounded root-relative HTTP path");
    if value.len() > URL_LIMIT
        || !value.starts_with('/')
        || value.starts_with("//")
        || value
            .bytes()
            .any(|byte| !(b'!'..=b'~').contains(&byte) || matches!(byte, b'\\' | b'#'))
    {
        return Err(invalid_path());
    }
    let path = value.split_once('?').map_or(value, |(path, _)| path);
    if path
        .as_bytes()
        .windows(3)
        .any(|bytes| matches!(bytes, b"%2f" | b"%2F" | b"%5c" | b"%5C" | b"%00"))
    {
        return Err(invalid_path());
    }
    let parsed =
        url::Url::parse(&format!("http://127.0.0.1{value}")).map_err(|_| invalid_path())?;
    if parsed.path() != path {
        return Err(invalid_path());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserColorScheme {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserViewport {
    pub width: u16,
    pub height: u16,
    pub color_scheme: Option<BrowserColorScheme>,
}

impl BrowserViewport {
    pub fn validate(self) -> Result<(), BrowserError> {
        if (1..=4096).contains(&self.width) && (1..=4096).contains(&self.height) {
            Ok(())
        } else {
            Err(invalid("browser viewport dimensions must be 1–4096 pixels"))
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserOwner {
    Human,
    Proc(ProcInstance),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveOptions {
    #[serde(default)]
    pub screenshot: bool,
    pub after: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserModifier {
    Shift,
    Control,
    Alt,
    Meta,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserOp {
    Navigate {
        target: BrowserTarget,
    },
    Back,
    Forward,
    Reload,
    Click {
        target: String,
    },
    Type {
        target: String,
        text: String,
        clear: bool,
    },
    Press {
        key: String,
        modifiers: Vec<BrowserModifier>,
    },
    Select {
        target: String,
        values: Vec<String>,
    },
    Hover {
        target: String,
    },
    Scroll {
        target: Option<String>,
        dx: i32,
        dy: i32,
    },
    Upload {
        target: String,
        paths: Vec<String>,
    },
    Resize {
        viewport: BrowserViewport,
    },
    Dialog {
        accept: bool,
        prompt_text: Option<String>,
    },
    Eval {
        expr: String,
    },
}

impl fmt::Debug for BrowserOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Navigate { .. } => "Navigate",
            Self::Back => "Back",
            Self::Forward => "Forward",
            Self::Reload => "Reload",
            Self::Click { .. } => "Click",
            Self::Type { .. } => "Type(<redacted>)",
            Self::Press { .. } => "Press",
            Self::Select { .. } => "Select",
            Self::Hover { .. } => "Hover",
            Self::Scroll { .. } => "Scroll",
            Self::Upload { .. } => "Upload",
            Self::Resize { .. } => "Resize",
            Self::Dialog { .. } => "Dialog(<redacted>)",
            Self::Eval { .. } => "Eval(<redacted>)",
        })
    }
}

impl BrowserOp {
    pub fn validate(&self) -> Result<(), BrowserError> {
        match self {
            Self::Navigate { target } => target.validate(),
            Self::Back | Self::Forward | Self::Reload => Ok(()),
            Self::Click { target } | Self::Hover { target } => validate_ref(target),
            Self::Type { target, text, .. } => {
                validate_ref(target)?;
                validate_input(text)
            }
            Self::Press { key, modifiers } => {
                if key.is_empty()
                    || key.len() > 32
                    || key.chars().any(char::is_control)
                    || modifiers.len() > 4
                    || modifiers
                        .iter()
                        .enumerate()
                        .any(|(index, value)| modifiers[..index].contains(value))
                {
                    Err(invalid("invalid browser key or modifiers"))
                } else {
                    Ok(())
                }
            }
            Self::Select { target, values } => {
                validate_ref(target)?;
                if values.len() > 32
                    || values
                        .iter()
                        .any(|value| value.len() > 256 || value.chars().any(char::is_control))
                {
                    return Err(invalid("invalid browser selected values"));
                }
                Ok(())
            }
            Self::Scroll { target, dx, dy } => {
                if let Some(target) = target {
                    validate_ref(target)?;
                }
                if dx.unsigned_abs().max(dy.unsigned_abs()) > 16_384 {
                    return Err(invalid("browser scroll exceeds its limit"));
                }
                Ok(())
            }
            Self::Upload { target, paths } => {
                validate_ref(target)?;
                if !(1..=8).contains(&paths.len())
                    || paths.iter().any(|path| !valid_upload_path(path))
                {
                    return Err(invalid(
                        "browser upload requires bounded workspace-relative file paths",
                    ));
                }
                Ok(())
            }
            Self::Resize { viewport } => viewport.validate(),
            Self::Dialog {
                accept,
                prompt_text,
            } => match prompt_text {
                Some(text) if *accept => validate_input(text),
                Some(_) => Err(invalid("a dismissed browser dialog takes no prompt text")),
                None => Ok(()),
            },
            Self::Eval { expr } => {
                if expr.trim().is_empty() {
                    return Err(invalid("browser expression is empty"));
                }
                validate_input(expr)
            }
        }
    }
}

fn validate_ref(reference: &str) -> Result<(), BrowserError> {
    if (1..=128).contains(&reference.len())
        && reference
            .bytes()
            .all(|byte| name_byte(byte) || matches!(byte, b':' | b'.'))
    {
        Ok(())
    } else {
        Err(invalid("use an element ref from browser observe"))
    }
}

fn validate_input(value: &str) -> Result<(), BrowserError> {
    if value.len() <= INPUT_LIMIT && !value.contains('\0') {
        Ok(())
    } else {
        Err(invalid(
            "browser text input exceeds its limit or contains NUL",
        ))
    }
}

fn valid_upload_path(path: &str) -> bool {
    path.len() <= PATH_LIMIT
        && !path.contains(|c: char| c.is_control() || c == '\\' || c == ':')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserRequest {
    Open {
        session: Option<SessionId>,
        location: BrowserLocation,
        target: BrowserTarget,
        #[serde(default)]
        profile: BrowserProfile,
        viewport: Option<BrowserViewport>,
    },
    Observe {
        handle: BrowserHandle,
        #[serde(default)]
        opts: ObserveOptions,
    },
    Act {
        handle: BrowserHandle,
        op: BrowserOp,
    },
    Close {
        handle: BrowserHandle,
    },
    List {
        session: Option<SessionId>,
    },
    TakeControl {
        handle: BrowserHandle,
    },
    Release {
        handle: BrowserHandle,
    },
    SetProfile {
        handle: BrowserHandle,
        profile: BrowserProfile,
    },
    ApproveEval {
        handle: BrowserHandle,
        digest: [u8; 32],
    },
    Handoff {
        block: crate::BlockRef,
    },
}

impl BrowserRequest {
    pub fn validate(&self) -> Result<(), BrowserError> {
        match self {
            Self::Open {
                location,
                target,
                profile,
                viewport,
                ..
            } => {
                profile.validate(*location)?;
                target.validate()?;
                if let (BrowserLocation::Host(executor), BrowserTarget::HostPort { host, .. }) =
                    (location, target)
                    && executor != host
                {
                    return Err(invalid(
                        "Host browser and HostPort target must name the same host",
                    ));
                }
                if let Some(viewport) = viewport {
                    viewport.validate()?;
                }
                Ok(())
            }
            Self::Act { op, .. } => op.validate(),
            // The receiving host must also check the actual mounted location.
            Self::SetProfile { profile, .. } => profile.validate(BrowserLocation::Client),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserInfo {
    pub handle: BrowserHandle,
    pub location: BrowserLocation,
    pub target: BrowserTarget,
    pub profile: BrowserProfile,
    pub created_by: BrowserOwner,
    pub controlled_by: BrowserOwner,
    pub state: PageState,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PageState {
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub evaluation: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PageElement {
    #[serde(rename = "ref")]
    pub reference: String,
    pub parent: Option<String>,
    pub role: String,
    pub name: String,
    pub rect: Option<BrowserRect>,
    pub disabled: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserDiagnosticKind {
    Console,
    PageError,
    RequestFailed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserDiagnostic {
    pub seq: u64,
    pub kind: BrowserDiagnosticKind,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserScreenshot {
    pub width: u32,
    pub height: u32,
    pub evidence: crate::entry::BrowserEvidence,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PageView {
    pub state: PageState,
    pub elements: Vec<PageElement>,
    pub diagnostics: Vec<BrowserDiagnostic>,
    pub cursor: u64,
    pub screenshot: Option<BrowserScreenshot>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserReply {
    Opened(BrowserHandle),
    Observed(Box<PageView>),
    Acted(PageState),
    Listed(Vec<BrowserInfo>),
    Ack,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum BrowserError {
    #[error("Host browser is unavailable")]
    HostUnsupported,
    #[error("this browser is controlled by a human")]
    HumanControlled,
    #[error("browser handle was not found")]
    UnknownHandle,
    #[error("browser requires an attached Client window")]
    ClientUnavailable,
    #[error("browser element is stale. Observe the current page again")]
    StaleElement,
    #[error("an authorized browser capture is unavailable")]
    CaptureUnavailable,
    #[error("browser evaluation requires one-use human approval")]
    EvalApprovalRequired { digest: [u8; 32] },
    #[error("browser operation is unavailable: {0}")]
    Unimplemented(String),
    #[error("invalid browser request: {0}")]
    InvalidRequest(String),
    #[error("browser operation failed: {0}")]
    Driver(String),
    #[error("file upload is unsupported in a scoped peer browser")]
    UnsupportedInScopedBrowser,
}

fn invalid(message: &str) -> BrowserError {
    BrowserError::InvalidRequest(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AccessMode, CallerPrincipal, Capability, DriverAdmission, DriverKind, GateError, Kernel,
        Operation, ProcId, ProcKind, SessionRecord, SpawnRequest, WorkspaceId, WorkspaceIdentity,
        WorkspaceRegistration,
    };

    #[test]
    fn portable_urls_reject_ambiguous_and_credentialed_authorities() {
        assert_eq!(
            normalize_http_url("HTTPS://example.test:443/a#part").unwrap(),
            "https://example.test/a#part"
        );
        for input in [
            "https://user:secret@example.test/",
            "https://@example.test/",
            "https://%40example.test/",
            "https://example.test\\@target.test/",
            "https:///example.test/",
            "https:example.test/",
            " https://example.test/",
            "https://foo\n@example.test/",
            "file:///private.html",
            "javascript:alert(1)",
        ] {
            let error = normalize_http_url(input).unwrap_err();
            assert!(matches!(error, BrowserError::InvalidRequest(_)));
            assert!(!error.to_string().contains(input));
        }
        assert!(validate_host_port_path("/app/index.html?tab=one").is_ok());
        for path in [
            "//elsewhere/path",
            "/%2e%2e/escape",
            "/a/../b",
            "/%2f",
            "/a\\b",
            "/file#fragment",
        ] {
            assert!(validate_host_port_path(path).is_err(), "{path}");
        }
    }

    #[test]
    fn browser_wire_surface_is_closed_and_bounded() {
        let handle = BrowserHandle {
            session: SessionId([4; 16]),
            id: [5; 16],
        };
        assert_eq!(handle.to_string().parse::<BrowserHandle>().unwrap(), handle);
        let shifted = BrowserHandle {
            id: [6; 16],
            ..handle
        };
        assert_ne!(handle.eval_digest("one"), shifted.eval_digest("one"));
        assert_ne!(handle.eval_digest("one"), handle.eval_digest("one "));

        let operation = BrowserOp::Type {
            target: "e-12".into(),
            text: "private input".into(),
            clear: true,
        };
        assert!(operation.validate().is_ok());
        assert!(!format!("{operation:?}").contains("private input"));
        assert!(
            BrowserOp::Click {
                target: "input[name=x]".into()
            }
            .validate()
            .is_err()
        );
        assert!(
            BrowserOp::Upload {
                target: "e-1".into(),
                paths: vec!["../elsewhere".into()]
            }
            .validate()
            .is_err()
        );
        assert!(serde_json::from_str::<BrowserOp>(r#""get_cookies""#).is_err());
        assert!(
            serde_json::from_str::<BrowserOp>(
                r#"{"click":{"target":"e1","headers":{"Authorization":"ignored"}}}"#
            )
            .is_err()
        );
        let request = BrowserRequest::Open {
            session: Some(handle.session),
            location: BrowserLocation::Host(HostId([1; 32])),
            target: BrowserTarget::Url("https://example.test".into()),
            profile: BrowserProfile::Persistent("personal".into()),
            viewport: None,
        };
        assert!(request.validate().is_err());
        assert_eq!(
            serde_json::from_str::<BrowserRequest>(&serde_json::to_string(&request).unwrap())
                .unwrap(),
            request
        );
    }

    #[test]
    fn gate_fences_exact_owner_session_capability_and_mode() {
        let (mut kernel, session, caller) = browser_agent(AccessMode::Ask);
        let owner = BrowserOwner::Proc(caller.proc_claims().unwrap().instance);
        let BrowserOwner::Proc(instance) = owner else {
            unreachable!()
        };
        let stale = BrowserOwner::Proc(ProcInstance {
            instance_gen: instance.instance_gen + 1,
            ..instance
        });
        const NOW: u64 = 50;
        for operation in [
            Operation::BrowserOpen(session),
            Operation::BrowserList(session),
            Operation::BrowserRead(session, owner),
            Operation::BrowserAct(session, owner),
        ] {
            assert_eq!(kernel.authorize(&caller, operation, NOW), Ok(()));
        }
        for operation in [
            Operation::BrowserRead(session, BrowserOwner::Human),
            Operation::BrowserAct(session, stale),
            Operation::BrowserOpen(SessionId([7; 16])),
            Operation::BrowserCapture(session, owner),
            Operation::BrowserManage(session),
            Operation::BrowserEval(session),
        ] {
            assert_eq!(
                kernel.authorize(&caller, operation, NOW),
                Err(GateError::Unauthorized)
            );
        }
        let mut capture = caller.proc_claims().unwrap().clone();
        capture.capabilities.insert(Capability::CapturePreview);
        assert_eq!(
            kernel.authorize(
                &CallerPrincipal::from_proc_claims(capture.clone()),
                Operation::BrowserCapture(session, owner),
                NOW
            ),
            Ok(())
        );
        capture.capabilities.remove(&Capability::BrowserRead);
        assert_eq!(
            kernel.authorize(
                &CallerPrincipal::from_proc_claims(capture),
                Operation::BrowserCapture(session, owner),
                NOW
            ),
            Err(GateError::Unauthorized)
        );
        assert_eq!(
            kernel.authorize(
                &CallerPrincipal::human_root(),
                Operation::BrowserEval(session),
                NOW
            ),
            Ok(())
        );
        kernel
            .mutate(|tx| {
                tx.configure_builtin(
                    &CallerPrincipal::human_root(),
                    instance,
                    crate::WorkMode::Plan,
                    AccessMode::ReadOnly,
                    NOW,
                )
            })
            .unwrap();
        assert_eq!(
            kernel.authorize(&caller, Operation::BrowserAct(session, owner), NOW),
            Err(GateError::Unauthorized)
        );
        assert_eq!(
            kernel.authorize(&caller, Operation::BrowserOpen(session), NOW),
            Err(GateError::Unauthorized)
        );
        assert_eq!(
            kernel.authorize(&caller, Operation::BrowserRead(session, owner), NOW),
            Ok(())
        );
    }

    fn browser_agent(mode: AccessMode) -> (Kernel, SessionId, CallerPrincipal) {
        let mut kernel = Kernel::new(HostId([1; 32]));
        let human = CallerPrincipal::human_root();
        let workspace = WorkspaceId([2; 16]);
        let session = SessionId([3; 16]);
        kernel
            .mutate(|tx| {
                tx.register_workspace(
                    &human,
                    WorkspaceRegistration {
                        id: workspace,
                        root: std::env::current_dir().unwrap(),
                        generation: 1,
                        identity: WorkspaceIdentity {
                            device: 1,
                            inode: 1,
                        },
                    },
                )
            })
            .unwrap();
        kernel
            .mutate(|tx| {
                tx.create_session(
                    &human,
                    SessionRecord {
                        id: session,
                        workspace,
                        title: "Browser".into(),
                        created_ms: 1,
                    },
                    1,
                )
            })
            .unwrap();
        let admission = DriverAdmission {
            account_authorized: true,
            ..DriverAdmission::default()
        };
        let instance = kernel
            .mutate(|tx| {
                tx.begin_spawn(
                    &human,
                    session,
                    SpawnRequest {
                        kind: ProcKind::Agent,
                        driver: DriverKind::Builtin,
                        access_mode: mode,
                        granted_caps: [
                            Capability::BrowserOpen,
                            Capability::BrowserRead,
                            Capability::BrowserAct,
                        ]
                        .into(),
                        ..SpawnRequest::default()
                    },
                    admission,
                    ProcId([4; 16]),
                    1,
                )
            })
            .unwrap()
            .instance;
        kernel
            .mutate(|tx| tx.complete_start(instance, admission, 2))
            .unwrap();
        kernel
            .mutate(|tx| tx.transition(instance, crate::ProcState::Idle, 2))
            .unwrap();
        let caller = CallerPrincipal::from_proc_claims(kernel.proc_claims(instance, 100).unwrap());
        (kernel, session, caller)
    }
}
