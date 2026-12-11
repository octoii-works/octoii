use crate::{
    error::DaemonError,
    platform::workspace::{identity, open_workspace},
};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use octoii_core::{PtySize, WorkspaceIdentity, WorkspaceRegistration, secrets::Redacted};
use octoii_runtime::profile::{CredentialKey, CredentialStore};
use octoii_term::{
    HolderAuthToken, HolderCredentialStore, HolderLaunchConfig, HolderLauncher, LaunchError,
    TermCheckpoint, TermError, TermManager, TermOptions, TermSpawnSpec,
    process::{self, PreExecHook, ProcessError, PtyProcess, VerifiedDirectory},
};

const DEVICE_MARKER: &str = "__OCTOII_WORKSPACE_DEVICE";
const INODE_MARKER: &str = "__OCTOII_WORKSPACE_INODE";
const COMMAND_SANDBOX_MARKER: &str = "__OCTOII_DECLARED_COMMAND";
pub(crate) const HOLDER_ENTRY: &str = "__term-holder";

pub fn run_term_holder_entry(args: impl IntoIterator<Item = OsString>) -> crate::Result<()> {
    let config = HolderLaunchConfig::from_args(args).map_err(io::Error::other)?;
    octoii_term::run_holder_main(config.with_spawn(spawn_in_workspace))
        .map_err(io::Error::other)?;
    Ok(())
}

fn take_marker(env: &mut BTreeMap<OsString, OsString>, marker: &str) -> Option<u64> {
    env.remove(OsStr::new(marker))?.to_str()?.parse().ok()
}

fn spawn_in_workspace(spec: &TermSpawnSpec) -> process::Result<PtyProcess> {
    let mut spec = spec.clone();
    let device = take_marker(&mut spec.env, DEVICE_MARKER)
        .ok_or(ProcessError::Invalid("missing workspace device"))?;
    let inode = take_marker(&mut spec.env, INODE_MARKER)
        .ok_or(ProcessError::Invalid("missing workspace inode"))?;
    let root = spec
        .cwd
        .as_deref()
        .ok_or(ProcessError::Invalid("missing workspace path"))?;
    let directory = open_workspace(root)?;
    if identity(&directory)? != (WorkspaceIdentity { device, inode }) {
        return Err(ProcessError::Invalid("workspace identity changed"));
    }
    let sandboxed = spec.env.remove(OsStr::new(COMMAND_SANDBOX_MARKER));
    let isolation = if let Some(sandboxed) = sandboxed {
        if sandboxed != "1" {
            return Err(ProcessError::Invalid("unknown declared Command sandbox"));
        }
        let prepared = octoii_sandbox::prepare_workspace_exec(
            spec.program.clone(),
            root.to_owned(),
            &directory,
        )
        .map_err(io::Error::other)?;
        spec.program.clone_from(&prepared.program);
        spec.args.splice(0..0, prepared.args.iter().cloned());
        // SAFETY: the holder pins the cwd, clears inherited FDs, and runs
        // this allocation-free child isolation hook immediately before exec.
        unsafe { PreExecHook::new(move || prepared.apply()) }
    } else {
        // SAFETY: this hook performs no operations in the fork child.
        unsafe { PreExecHook::new(|| Ok(())) }
    };
    PtyProcess::spawn_with_pre_exec(
        &spec,
        Some(VerifiedDirectory::from_file(directory)?),
        isolation,
    )
}

pub(crate) fn confine_workspace_command(spec: &mut TermSpawnSpec) {
    spec.interactive_shell = false;
    spec.env
        .retain(|name, _| matches!(name.to_str(), Some(DEVICE_MARKER | INODE_MARKER)));
    spec.env.insert(COMMAND_SANDBOX_MARKER.into(), "1".into());
    spec.env.insert("PATH".into(), "/usr/bin:/bin".into());
    spec.env.insert("TERM".into(), "dumb".into());
}

pub(crate) fn spawn_spec(
    program: &str,
    args: &[String],
    root: &WorkspaceRegistration,
    size: Option<PtySize>,
    overrides: &BTreeMap<String, String>,
) -> io::Result<TermSpawnSpec> {
    let mut spec = TermSpawnSpec::new(program);
    spec.args = args.iter().map(OsString::from).collect();
    spec.cwd = Some(root.root.clone());
    spec.size = size.map(term_size).unwrap_or_default();
    spec.interactive_shell = supported_shell(&spec.program) && args.is_empty();
    spec.env = std::env::vars_os()
        .filter(|(name, _)| pass_default_environment(name))
        .collect();
    spec.env
        .entry("TERM".into())
        .or_insert_with(|| "xterm-256color".into());
    for (key, value) in overrides {
        if reserved(key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "reserved environment variable in Proc launch",
            ));
        }
        spec.env.insert(key.into(), value.into());
    }
    spec.env.insert(
        DEVICE_MARKER.into(),
        root.identity.device.to_string().into(),
    );
    spec.env
        .insert(INODE_MARKER.into(), root.identity.inode.to_string().into());
    Ok(spec)
}

fn supported_shell(program: &Path) -> bool {
    matches!(
        program.file_name().and_then(OsStr::to_str),
        Some("sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "tcsh")
    )
}

pub(crate) fn pass_default_environment(name: &OsStr) -> bool {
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

fn reserved(name: &str) -> bool {
    name.starts_with("OCTOII_")
        || name.starts_with("__OCTOII_")
        || name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || matches!(name, "OSC7577_TOKEN" | "OSC7901_TOKEN")
}

pub(crate) fn term_size(size: PtySize) -> octoii_term::PtySize {
    octoii_term::PtySize {
        cols: size.cols,
        rows: size.rows,
    }
}

struct HolderCredentials {
    directory: PathBuf,
    credentials: Arc<dyn CredentialStore>,
}

impl HolderCredentialStore for HolderCredentials {
    fn load(&self, generation: u64) -> io::Result<HolderAuthToken> {
        let name = format!("term-holder.{generation}.v1");
        CredentialKey::named(&self.directory, &name)?
            .load_32(self.credentials.as_ref())
            .map(HolderAuthToken::from_bytes)
    }

    fn store(&self, generation: u64, token: &HolderAuthToken) -> io::Result<()> {
        let name = format!("term-holder.{generation}.v1");
        self.credentials.store(
            CredentialKey::named(&self.directory, &name)?,
            &Redacted::new(token.as_bytes().to_vec()),
        )
    }
}

/// Resolves the current holder for new launches and exact older generations for recovery.
pub(crate) struct PtyDriver {
    launcher: HolderLauncher,
    active: Option<TermManager>,
}

impl PtyDriver {
    pub(crate) fn new(profile: &Path, credentials: Arc<dyn CredentialStore>) -> io::Result<Self> {
        let launcher = HolderLauncher::new(
            profile.join("pt"),
            std::env::current_exe()?,
            Arc::new(HolderCredentials {
                directory: profile.to_owned(),
                credentials,
            }),
        )
        .with_entry_argument(HOLDER_ENTRY);
        Ok(Self {
            launcher,
            active: None,
        })
    }

    pub(crate) fn socket(&self, generation: u64) -> PathBuf {
        self.launcher.socket(generation)
    }

    pub(crate) fn current_generation(&self) -> Result<Option<u64>, LaunchError> {
        self.launcher.current_generation()
    }

    pub(crate) async fn reclaim(
        &mut self,
        generation: u64,
        current: Option<u64>,
        checkpoints: Vec<TermCheckpoint>,
    ) -> Result<TermManager, LaunchError> {
        let manager = self
            .launcher
            .connect_generation(generation, TermOptions::default(), checkpoints)
            .await?;
        if current == Some(generation) {
            self.active = Some(manager.clone());
        }
        Ok(manager)
    }

    pub(crate) async fn primary(&mut self) -> Result<TermManager, DaemonError> {
        use crate::store::host_error;
        if let Some(manager) = &self.active {
            match tokio::time::timeout(std::time::Duration::from_secs(5), manager.holder_stats())
                .await
            {
                Ok(Ok(_)) => return Ok(manager.clone()),
                Ok(Err(TermError::Disconnected)) => self.active = None,
                Ok(Err(error)) => return Err(host_error(error)),
                Err(error) => return Err(host_error(error)),
            }
        }
        let manager = self
            .launcher
            .connect_or_spawn_holder(TermOptions::default(), Vec::new())
            .await
            .map_err(host_error)?;
        self.active = Some(manager.clone());
        Ok(manager)
    }

    pub(crate) fn invalidate(&mut self) {
        self.active = None;
    }
}

pub(crate) struct PtyLaunch {
    pub(crate) spec: TermSpawnSpec,
    pub(crate) sync_snapshots: bool,
}

pub(crate) struct SpawnedPty {
    pub(crate) manager: TermManager,
    pub(crate) handle: octoii_term::TermHandle,
    pub(crate) id: octoii_term::TermId,
}

pub(crate) struct PtyLaunchFailure {
    pub(crate) state: octoii_core::ProcState,
    pub(crate) error: DaemonError,
}

impl octoii_core::ProcDriver for &mut PtyDriver {
    type Launch = PtyLaunch;
    type Handle = SpawnedPty;
    type Error = PtyLaunchFailure;

    async fn spawn(self, launch: PtyLaunch) -> Result<SpawnedPty, PtyLaunchFailure> {
        use crate::store::host_error;
        use octoii_core::{GateError, ProcState};

        let manager = self.primary().await.map_err(|error| PtyLaunchFailure {
            state: ProcState::Failed {
                reason: error.to_string(),
            },
            error,
        })?;
        let id = if launch.sync_snapshots {
            manager
                .spawn_with_screen_observations(
                    launch.spec,
                    crate::exec::pty_snapshots::filter(None),
                )
                .await
        } else {
            manager.spawn(launch.spec).await
        }
        .map_err(|error| {
            if matches!(error, TermError::Disconnected | TermError::Io(_)) {
                self.invalidate();
            }
            let state = match error {
                TermError::Rejected(_) | TermError::InvalidSize => ProcState::Failed {
                    reason: error.to_string(),
                },
                _ => ProcState::Unknown,
            };
            PtyLaunchFailure {
                state,
                error: host_error(error),
            }
        })?;
        let handle = manager.get(id).ok_or_else(|| PtyLaunchFailure {
            state: ProcState::Unknown,
            error: GateError::Driver("spawned holder terminal is missing".into()).into(),
        })?;
        Ok(SpawnedPty {
            manager,
            handle,
            id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::WorkspaceId;

    #[test]
    fn holder_custody_preserves_exact_generation_without_replacing_a_token() {
        use octoii_runtime::profile::MemoryCredentialStore;

        let profile = tempfile::tempdir().unwrap();
        let credentials = Arc::new(MemoryCredentialStore::default());
        let holder = HolderCredentials {
            directory: profile.path().to_owned(),
            credentials: credentials.clone(),
        };
        holder
            .store(1, &HolderAuthToken::from_bytes([1; 32]))
            .unwrap();
        holder
            .store(2, &HolderAuthToken::from_bytes([2; 32]))
            .unwrap();
        holder
            .store(1, &HolderAuthToken::from_bytes([9; 32]))
            .unwrap();
        let restarted = HolderCredentials {
            directory: profile.path().to_owned(),
            credentials,
        };
        assert_eq!(restarted.load(1).unwrap().as_bytes(), &[1; 32]);
        assert_eq!(restarted.load(2).unwrap().as_bytes(), &[2; 32]);
        assert_eq!(
            restarted.load(3).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn holder_validates_workspace_inode_before_exec() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("cwd");
        std::fs::create_dir(&cwd).unwrap();
        let registration = WorkspaceRegistration {
            id: WorkspaceId([1; 16]),
            identity: crate::platform::workspace::workspace_identity(&cwd).unwrap(),
            root: cwd.clone(),
            generation: 1,
        };
        let request =
            spawn_spec("/usr/bin/true", &[], &registration, None, &BTreeMap::new()).unwrap();
        std::fs::rename(&cwd, root.path().join("former")).unwrap();
        std::fs::create_dir(&cwd).unwrap();
        assert!(matches!(
            spawn_in_workspace(&request),
            Err(ProcessError::Invalid("workspace identity changed"))
        ));
    }

    #[test]
    fn native_workspace_confinement_excludes_repository_metadata_and_credentials() {
        use std::{
            fs,
            time::{Duration, Instant},
        };

        let directory = tempfile::tempdir().unwrap();
        let original_git = directory.path().join("original/.git");
        fs::create_dir_all(&original_git).unwrap();
        let outside = original_git.join("config");
        fs::write(&outside, b"private").unwrap();
        let root = directory.path().canonicalize().unwrap().join("checkout");
        fs::create_dir(&root).unwrap();
        let registration = WorkspaceRegistration {
            id: WorkspaceId([1; 16]),
            identity: crate::platform::workspace::workspace_identity(&root).unwrap(),
            root: root.clone(),
            generation: 1,
        };
        let args = vec![
            "-c".into(),
            r#"
                test -z "${OCTOII_TOKEN+set}" && test -z "${HOME+set}" || exit 11
                if /bin/cat "$1" > /dev/null 2>&1; then exit 12; fi
                if (printf changed > "$1") 2>/dev/null; then exit 13; fi
                printf confined > result
            "#
            .into(),
            "fixture".into(),
            outside.to_string_lossy().into_owned(),
        ];
        let mut spec = spawn_spec("/bin/sh", &args, &registration, None, &BTreeMap::new()).unwrap();
        spec.env
            .insert("OCTOII_TOKEN".into(), "fixture-token".into());
        confine_workspace_command(&mut spec);
        let mut process = spawn_in_workspace(&spec).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            if let Some(exit) = process.try_wait().unwrap() {
                break exit;
            }
            let _ = process.read_output(&mut [0; 256]);
            assert!(Instant::now() < deadline, "confined child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(exit.code, Some(0));
        assert_eq!(fs::read(root.join("result")).unwrap(), b"confined");
        assert_eq!(fs::read(outside).unwrap(), b"private");
    }

    #[test]
    fn requested_environment_cannot_replace_daemon_owned_credentials() {
        let root = tempfile::tempdir().unwrap();
        let registration = WorkspaceRegistration {
            id: WorkspaceId([1; 16]),
            identity: crate::platform::workspace::workspace_identity(root.path()).unwrap(),
            root: root.path().to_owned(),
            generation: 1,
        };
        for name in [
            "OCTOII_TOKEN",
            "OCTOII_SOCK",
            DEVICE_MARKER,
            "DYLD_INSERT_LIBRARIES",
        ] {
            let overrides = BTreeMap::from([(name.into(), "caller value".into())]);
            let result = spawn_spec("/bin/sh", &[], &registration, None, &overrides);
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidInput));
        }
    }
}
