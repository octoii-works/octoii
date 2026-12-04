use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use nix::{libc, unistd::geteuid};
use octoii_client::proc_os::ProcRpcError;
use octoii_core::proc_kernel::{
    AgentProfile, AgentSummary, DriverKind, GateError, ProcKind, SpawnRequest,
};

use super::store::host_error;

const PROFILE_LIMIT: u64 = 128 * 1024;

type Result<T> = std::result::Result<T, ProcRpcError>;

fn directory() -> io::Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "agent configuration directory is unavailable",
            )
        })?;
    Ok(config.join("octoii").join("agents"))
}

pub(super) fn list() -> Result<Vec<AgentSummary>> {
    let agents = match fs::read_dir(directory().map_err(host_error)?) {
        Ok(agents) => agents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(host_error(error)),
    };
    let mut summaries = Vec::new();
    for entry in agents {
        let entry = entry.map_err(host_error)?;
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "md")
            && let Some(name) = path.file_stem().and_then(|name| name.to_str())
        {
            summaries.push(AgentSummary::from(&load(&path, name)?));
        }
    }
    summaries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    Ok(summaries)
}

pub(super) fn prepare(mut request: SpawnRequest) -> Result<(SpawnRequest, Option<AgentProfile>)> {
    let DriverKind::Pty { agent } = &request.driver else {
        return Err(
            GateError::Unsupported("only the native Pty driver is registered".into()).into(),
        );
    };
    let Some(name) = agent else {
        return Ok((request, None));
    };
    if request.kind != ProcKind::Agent || !valid_name(name) {
        return Err(GateError::InvalidRequest("invalid named Pty agent".into()).into());
    }
    let path = directory().map_err(host_error)?.join(format!("{name}.md"));
    let profile = load(&path, name)?;
    let Some(command) = profile.command.clone() else {
        return Err(
            GateError::Unsupported("agent profile does not describe a native Pty".into()).into(),
        );
    };
    if !request.program.is_empty() {
        return Err(GateError::InvalidRequest(
            "choose a named Agent or an explicit program".into(),
        )
        .into());
    }
    request.program = "/bin/sh".into();
    request
        .args
        .splice(0..0, ["-c".into(), command, "octoii-agent".into()]);
    Ok((request, Some(profile)))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn load(path: &Path, name: &str) -> Result<AgentProfile> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(host_error)?;
    let metadata = file.metadata().map_err(host_error)?;
    if !metadata.is_file() || metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(GateError::InvalidRequest(
            "agent profile is not controlled by the local user".into(),
        )
        .into());
    }
    let mut text = String::new();
    file.take(PROFILE_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(host_error)?;
    if text.len() as u64 > PROFILE_LIMIT {
        return Err(
            GateError::InvalidRequest("agent profile exceeds the size limit".into()).into(),
        );
    }
    AgentProfile::parse(name, &text)
        .map_err(|error| GateError::InvalidRequest(error.to_string()).into())
}
