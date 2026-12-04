use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use nix::libc;
use octoii_client::proc_os::{CredentialKey, ProcRpcError, load_credential, persist_credential};
use octoii_core::proc_kernel::{PtySize, WorkspaceIdentity, WorkspaceRegistration};
use octoii_term::{
    HolderAuthToken, HolderCredentialStore, HolderLaunchConfig, HolderLauncher, LaunchError,
    TermCheckpoint, TermError, TermManager, TermOptions, TermSpawnSpec,
    process::{self, PreExecHook, ProcessError, PtyProcess, VerifiedDirectory},
};

const DEVICE_MARKER: &str = "__OCTOII_WORKSPACE_DEVICE";
const INODE_MARKER: &str = "__OCTOII_WORKSPACE_INODE";
pub(super) const HOLDER_ENTRY: &str = "__term-holder";

pub fn run_term_holder_entry(args: impl IntoIterator<Item = OsString>) -> crate::Result<()> {
    let config = HolderLaunchConfig::from_args(args).map_err(io::Error::other)?;
    octoii_term::run_holder_main(config.with_spawn(spawn_in_workspace))
        .map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn open_workspace(path: &Path) -> io::Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

pub(super) fn workspace_identity(path: &Path) -> io::Result<WorkspaceIdentity> {
    identity(&open_workspace(path)?)
}

pub(super) fn identity(directory: &std::fs::File) -> io::Result<WorkspaceIdentity> {
    let metadata = directory.metadata()?;
    Ok(WorkspaceIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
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
    // SAFETY: this hook performs no operations in the fork child.
    let isolation = unsafe { PreExecHook::new(|| Ok(())) };
    PtyProcess::spawn_with_pre_exec(
        &spec,
        Some(VerifiedDirectory::from_file(directory)?),
        isolation,
    )
}

pub(super) fn spawn_spec(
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

pub(super) fn pass_default_environment(name: &OsStr) -> bool {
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
}

pub(super) fn term_size(size: PtySize) -> octoii_term::PtySize {
    octoii_term::PtySize {
        cols: size.cols,
        rows: size.rows,
    }
}

struct HolderCredentials(PathBuf);

impl HolderCredentialStore for HolderCredentials {
    fn load(&self, generation: u64) -> io::Result<HolderAuthToken> {
        load_credential(&self.0, CredentialKey::Holder(generation)).map(HolderAuthToken::from_bytes)
    }

    fn store(&self, generation: u64, token: &HolderAuthToken) -> io::Result<()> {
        persist_credential(&self.0, CredentialKey::Holder(generation), token.as_bytes())
    }
}

/// Resolves the current holder for new launches and exact older generations for recovery.
pub(super) struct PtyDriver {
    launcher: HolderLauncher,
    active: Option<TermManager>,
}

impl PtyDriver {
    pub(super) fn new(profile: &Path) -> io::Result<Self> {
        let launcher = HolderLauncher::new(
            profile.join("pt"),
            std::env::current_exe()?,
            Arc::new(HolderCredentials(profile.to_owned())),
        )
        .with_entry_argument(HOLDER_ENTRY);
        Ok(Self {
            launcher,
            active: None,
        })
    }

    pub(super) fn socket(&self, generation: u64) -> PathBuf {
        self.launcher.socket(generation)
    }

    pub(super) fn current_generation(&self) -> Result<Option<u64>, LaunchError> {
        self.launcher.current_generation()
    }

    pub(super) async fn reclaim(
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

    pub(super) async fn primary(&mut self) -> Result<TermManager, ProcRpcError> {
        use super::store::host_error;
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

    pub(super) fn invalidate(&mut self) {
        self.active = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::proc_kernel::WorkspaceId;

    #[test]
    fn holder_validates_workspace_inode_before_exec() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("cwd");
        std::fs::create_dir(&cwd).unwrap();
        let registration = WorkspaceRegistration {
            id: WorkspaceId([1; 16]),
            identity: workspace_identity(&cwd).unwrap(),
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
    fn requested_environment_cannot_replace_daemon_owned_credentials() {
        let root = tempfile::tempdir().unwrap();
        let registration = WorkspaceRegistration {
            id: WorkspaceId([1; 16]),
            identity: workspace_identity(root.path()).unwrap(),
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
