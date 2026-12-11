//! Out-of-process PTY holder launcher (`octoii-term`) with verified directory pinning,
//! OS sandbox pre-exec hook (`octoii-sandbox`), and per-PTY HMAC OSC token reservation.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nix::libc;
use octoii_core::{PtySize, TerminalKey, secrets::Redacted};
use octoii_runtime::CredentialStore;
use octoii_sandbox::{SandboxNetPolicy, ScopedMount, ScopedPolicy};
use octoii_term::{
    HolderAuthToken, HolderCredentialStore, HolderLaunchConfig, HolderLauncher, KeyInput,
    TermError, TermHandle, TermId, TermManager, TermOptions, TermSpawnSpec,
    process::{self, PreExecHook, ProcessError, PtyProcess, VerifiedDirectory},
};
use serde::{Deserialize, Serialize};

const DEVICE_MARKER: &str = "__OCTOII_DIR_DEVICE";
const INODE_MARKER: &str = "__OCTOII_DIR_INODE";
const SANDBOX_MARKER: &str = "__OCTOII_SANDBOX";
const SANDBOX_POLICY_MARKER: &str = "__OCTOII_SANDBOX_POLICY";
pub const HOLDER_ENTRY: &str = "__term-holder";

#[derive(Serialize, Deserialize)]
struct WireScopedMount {
    path: PathBuf,
    writable: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireNetPolicy {
    None,
    ProxyOnly {
        loopback_port: Option<u16>,
        unix_socket: Option<PathBuf>,
    },
    Full,
}

#[derive(Serialize, Deserialize)]
struct WireScopedPolicy {
    cwd: PathBuf,
    mounts: Vec<WireScopedMount>,
    net: WireNetPolicy,
}

impl From<&ScopedPolicy> for WireScopedPolicy {
    fn from(p: &ScopedPolicy) -> Self {
        Self {
            cwd: p.cwd.clone(),
            mounts: p
                .mounts
                .iter()
                .map(|m| WireScopedMount {
                    path: m.path.clone(),
                    writable: m.writable,
                })
                .collect(),
            net: match &p.net {
                SandboxNetPolicy::None => WireNetPolicy::None,
                SandboxNetPolicy::ProxyOnly {
                    loopback_port,
                    unix_socket,
                } => WireNetPolicy::ProxyOnly {
                    loopback_port: *loopback_port,
                    unix_socket: unix_socket.clone(),
                },
                SandboxNetPolicy::Full => WireNetPolicy::Full,
            },
        }
    }
}

impl From<WireScopedPolicy> for ScopedPolicy {
    fn from(w: WireScopedPolicy) -> Self {
        Self {
            cwd: w.cwd,
            mounts: w
                .mounts
                .into_iter()
                .map(|m| ScopedMount {
                    path: m.path,
                    writable: m.writable,
                })
                .collect(),
            net: match w.net {
                WireNetPolicy::None => SandboxNetPolicy::None,
                WireNetPolicy::ProxyOnly {
                    loopback_port,
                    unix_socket,
                } => SandboxNetPolicy::ProxyOnly {
                    loopback_port,
                    unix_socket,
                },
                WireNetPolicy::Full => SandboxNetPolicy::Full,
            },
        }
    }
}

/// Entrypoint executed when `octoii-daemon` re-execs itself as the out-of-process PTY holder.
pub fn run_term_holder_entry(args: impl IntoIterator<Item = OsString>) -> io::Result<()> {
    let config = HolderLaunchConfig::from_args(args).map_err(io::Error::other)?;
    octoii_term::run_holder_main(config.with_spawn(spawn_verified_pty)).map_err(io::Error::other)
}

pub fn open_verified_dir(path: &Path) -> io::Result<(File, u64, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    Ok((file, meta.dev(), meta.ino()))
}

fn take_marker(env: &mut BTreeMap<OsString, OsString>, marker: &str) -> Option<u64> {
    env.remove(OsStr::new(marker))?.to_str()?.parse().ok()
}

fn spawn_verified_pty(spec: &TermSpawnSpec) -> process::Result<PtyProcess> {
    let mut spec = spec.clone();
    let expected_dev = take_marker(&mut spec.env, DEVICE_MARKER)
        .ok_or(ProcessError::Invalid("missing verified directory device"))?;
    let expected_ino = take_marker(&mut spec.env, INODE_MARKER)
        .ok_or(ProcessError::Invalid("missing verified directory inode"))?;
    let cwd = spec
        .cwd
        .as_deref()
        .ok_or(ProcessError::Invalid("missing cwd"))?;

    let (dir, dev, ino) = open_verified_dir(cwd)?;
    if dev != expected_dev || ino != expected_ino {
        return Err(ProcessError::Invalid("directory identity changed"));
    }

    let sandboxed = spec.env.remove(OsStr::new(SANDBOX_MARKER));
    let sandbox_policy_raw = spec.env.remove(OsStr::new(SANDBOX_POLICY_MARKER));
    let hook = if let Some(val) = sandboxed {
        if val != "1" {
            return Err(ProcessError::Invalid("invalid sandbox marker"));
        }
        let policy = if let Some(raw_json) = sandbox_policy_raw {
            let text = raw_json
                .to_str()
                .ok_or(ProcessError::Invalid("non-UTF-8 sandbox policy"))?;
            let wire: WireScopedPolicy = serde_json::from_str(text)
                .map_err(|_| ProcessError::Invalid("malformed sandbox policy JSON"))?;
            ScopedPolicy::from(wire)
        } else {
            ScopedPolicy::workspace(cwd.to_owned())
        };
        let prepared =
            octoii_sandbox::prepare_scoped_exec(spec.program.clone(), policy, &dir)
                .map_err(io::Error::other)?;
        spec.program.clone_from(&prepared.program);
        spec.args.splice(0..0, prepared.args.iter().cloned());
        // SAFETY: holder pins cwd, clears FDs, and runs allocation-free isolation before exec.
        unsafe { PreExecHook::new(move || prepared.apply()) }
    } else {
        // SAFETY: no-op pre-exec hook.
        unsafe { PreExecHook::new(|| Ok(())) }
    };

    PtyProcess::spawn_with_pre_exec(&spec, Some(VerifiedDirectory::from_file(dir)?), hook)
}

/// Blocks callers from forging internal Octoii markers, loader overrides, or Tier 0 HMAC tokens.
pub fn is_reserved_env(name: &str) -> bool {
    name.starts_with("OCTOII_")
        || name.starts_with("__OCTOII_")
        || name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || name.starts_with("__XPC_DYLD_")
        || matches!(name, "OSC7577_TOKEN" | "OSC7901_TOKEN")
}

pub(crate) fn pass_default_env(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        matches!(
            name,
            "HOME"
                | "USER"
                | "LOGNAME"
                | "SHELL"
                | "PATH"
                | "LANG"
                | "TERM"
                | "COLORTERM"
                | "TZ"
                | "TMPDIR"
                | "XDG_CONFIG_HOME"
                | "XDG_DATA_HOME"
                | "XDG_CACHE_HOME"
        ) || name.starts_with("LC_")
    })
}

/// Builds a sanitized child environment from the allowlist (or minimal sandbox `PATH`)
/// and validates caller overrides against reserved internal/loader/HMAC variables.
pub(crate) fn build_sanitized_env(
    overrides: &BTreeMap<String, String>,
    sandboxed: bool,
) -> io::Result<BTreeMap<OsString, OsString>> {
    let mut env = if sandboxed {
        let mut minimal = BTreeMap::new();
        minimal.insert("PATH".into(), "/usr/bin:/bin".into());
        minimal
    } else {
        std::env::vars_os()
            .filter(|(k, _)| pass_default_env(k))
            .collect()
    };

    for (key, value) in overrides {
        if is_reserved_env(key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("reserved environment variable '{key}'"),
            ));
        }
        env.insert(key.into(), value.into());
    }
    Ok(env)
}

fn is_interactive_shell(program: &Path, args: &[String]) -> bool {
    args.is_empty()
        && matches!(
            program.file_name().and_then(OsStr::to_str),
            Some("sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "tcsh")
        )
}

/// Builds a sanitized `TermSpawnSpec` pinned to `(cwd, dev, ino)` with optional OS sandbox policy.
pub fn build_spawn_spec(
    program: &str,
    args: &[String],
    cwd: &Path,
    size: PtySize,
    overrides: &BTreeMap<String, String>,
    sandbox_policy: Option<&ScopedPolicy>,
) -> io::Result<TermSpawnSpec> {
    let sandboxed = sandbox_policy.is_some();
    let (_file, dev, ino) = open_verified_dir(cwd)?;
    let mut spec = TermSpawnSpec::new(program);
    spec.args = args.iter().map(OsString::from).collect();
    spec.cwd = Some(cwd.to_path_buf());
    spec.size = to_term_size(size);
    spec.interactive_shell = !sandboxed && is_interactive_shell(&spec.program, args);

    spec.env = build_sanitized_env(overrides, sandboxed)?;
    if let Some(policy) = sandbox_policy {
        spec.env
            .entry("TERM".into())
            .or_insert_with(|| "dumb".into());
        spec.env.insert(SANDBOX_MARKER.into(), "1".into());
        let encoded = serde_json::to_string(&WireScopedPolicy::from(policy))
            .map_err(io::Error::other)?;
        spec.env
            .insert(SANDBOX_POLICY_MARKER.into(), encoded.into());
    } else {
        spec.env
            .entry("TERM".into())
            .or_insert_with(|| "xterm-256color".into());
    }

    spec.env.insert(DEVICE_MARKER.into(), dev.to_string().into());
    spec.env.insert(INODE_MARKER.into(), ino.to_string().into());
    Ok(spec)
}

pub fn to_term_size(size: PtySize) -> octoii_term::PtySize {
    octoii_term::PtySize {
        cols: size.cols,
        rows: size.rows,
    }
}

pub fn to_term_key(key: TerminalKey) -> KeyInput {
    match key {
        TerminalKey::Bytes(bytes) => KeyInput::Bytes(bytes),
        TerminalKey::Enter => KeyInput::Enter,
        TerminalKey::Escape => KeyInput::Escape,
        TerminalKey::Backspace => KeyInput::Backspace,
    }
}

struct HolderCreds {
    credentials: Arc<dyn CredentialStore>,
}

impl HolderCredentialStore for HolderCreds {
    fn load(&self, generation: u64) -> io::Result<HolderAuthToken> {
        let name = format!("term-holder.{generation}.v1");
        self.credentials
            .load_32(&name)
            .map(HolderAuthToken::from_bytes)
    }

    fn store(&self, generation: u64, token: &HolderAuthToken) -> io::Result<()> {
        let name = format!("term-holder.{generation}.v1");
        self.credentials
            .store_32(&name, &Redacted::new(*token.as_bytes()))
    }
}

/// Manages the persistent out-of-process PTY holder lifecycle.
pub struct PtyManager {
    launcher: HolderLauncher,
    active: Option<TermManager>,
}

impl PtyManager {
    pub fn new(holder_dir: PathBuf, credentials: Arc<dyn CredentialStore>) -> io::Result<Self> {
        let holder_exe = match std::env::var_os("OCTOII_TERM_HOLDER_EXE") {
            Some(path) if !path.is_empty() => PathBuf::from(path),
            _ => std::env::current_exe()?,
        };
        Self::new_with_holder_exe(holder_dir, holder_exe, credentials)
    }

    pub fn new_with_holder_exe(
        holder_dir: PathBuf,
        holder_exe: PathBuf,
        credentials: Arc<dyn CredentialStore>,
    ) -> io::Result<Self> {
        let launcher = HolderLauncher::new(
            holder_dir,
            holder_exe,
            Arc::new(HolderCreds { credentials }),
        )
        .with_entry_argument(HOLDER_ENTRY);
        Ok(Self {
            launcher,
            active: None,
        })
    }

    async fn manager(&mut self) -> io::Result<TermManager> {
        if let Some(mgr) = &self.active {
            match tokio::time::timeout(Duration::from_secs(5), mgr.holder_stats()).await {
                Ok(Ok(_)) => return Ok(mgr.clone()),
                Ok(Err(TermError::Disconnected)) => self.active = None,
                Ok(Err(err)) => return Err(io::Error::other(err)),
                Err(err) => return Err(io::Error::other(err)),
            }
        }
        let options = TermOptions {
            auto_respond_queries: false,
            ..TermOptions::default()
        };
        let mgr = self
            .launcher
            .connect_or_spawn_holder(options, Vec::new())
            .await
            .map_err(io::Error::other)?;
        self.active = Some(mgr.clone());
        Ok(mgr)
    }

    pub async fn spawn(&mut self, spec: TermSpawnSpec) -> io::Result<(TermId, TermHandle)> {
        let mgr = self.manager().await?;
        let id = mgr.spawn(spec).await.map_err(|err| {
            if matches!(err, TermError::Disconnected | TermError::Io(_)) {
                self.active = None;
            }
            io::Error::other(err)
        })?;
        let handle = mgr
            .get(id)
            .ok_or_else(|| io::Error::other("spawned PTY handle missing"))?;
        Ok((id, handle))
    }
}
