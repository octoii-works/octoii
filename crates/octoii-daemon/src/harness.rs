//! Validation for host-local Direct accounts.
use crate::Result;
use octoii_core::DirectProvider;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountConfig {
    executable: Option<PathBuf>,
    #[serde(default)]
    credential_files: Vec<String>,
    #[serde(default)]
    secret_refs: BTreeMap<String, String>,
}

enum PathKind {
    Directory,
    File,
}

fn private_path(path: &Path, kind: PathKind) -> Result<PathBuf> {
    let metadata = path.symlink_metadata()?;
    let correct_kind = match kind {
        PathKind::Directory => metadata.is_dir(),
        PathKind::File => metadata.is_file(),
    };
    if !correct_kind
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other(
            "external account registration and credentials must be private to the host user",
        ));
    }
    path.canonicalize()
}

fn registered_account(
    root: &Path,
    provider: DirectProvider,
    id: &str,
) -> Result<(AccountConfig, PathBuf)> {
    if id.is_empty()
        || id.len() > 128
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch))
    {
        return Err(io::Error::other("invalid external account instance ID"));
    }
    let provider_dir = match provider {
        DirectProvider::Codex => "codex",
        DirectProvider::Claude => "claude",
    };
    let path = root.join("harness").join(provider_dir).join(id);
    let profile = path.join("profile");
    let config = path.join("instance.json");
    if private_path(&path, PathKind::Directory)? != path
        || private_path(&profile, PathKind::Directory)? != profile
        || private_path(&config, PathKind::File)? != config
    {
        return Err(io::Error::other(
            "external account registration and profile must be host-local",
        ));
    }
    Ok((
        serde_json::from_slice(&fs::read(config)?).map_err(io::Error::other)?,
        profile,
    ))
}

fn verify_credentials(profile: &Path, files: &[String]) -> Result<()> {
    for file in files {
        let mut parts = Path::new(file).components();
        if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
            return Err(io::Error::other(
                "external credential must be a profile-local file",
            ));
        }
        let path = profile.join(file);
        if private_path(&path, PathKind::File)? != path
            || fs::File::open(&path)?.metadata()?.len() == 0
        {
            return Err(io::Error::other(
                "external account credentials are unavailable",
            ));
        }
    }
    Ok(())
}

pub(crate) fn direct_account(
    root: &Path,
    provider: DirectProvider,
    id: &str,
) -> Result<(PathBuf, PathBuf)> {
    let (config, profile) = registered_account(root, provider, id)?;
    if config.credential_files.is_empty() || !config.secret_refs.is_empty() {
        return Err(io::Error::other(
            "Direct requires a private file-backed account",
        ));
    }
    verify_credentials(&profile, &config.credential_files)?;
    let executable =
        config
            .executable
            .filter(|path| path.is_absolute())
            .ok_or(io::Error::other(
                "Direct requires a registered absolute executable path",
            ))?;
    Ok((executable.canonicalize()?, profile))
}

pub(crate) fn registered_direct_accounts(root: &Path, provider: DirectProvider) -> Option<usize> {
    let folder = match provider {
        DirectProvider::Codex => "codex",
        DirectProvider::Claude => "claude",
    };
    let path = root.join("harness").join(folder);
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(0),
        Err(_) => return None,
    };
    let mut count = 0;
    for entry in entries.take(256) {
        let name = entry.ok()?.file_name();
        if name
            .to_str()
            .is_some_and(|name| direct_account(root, provider, name).is_ok())
        {
            count += 1;
        }
    }
    Some(count)
}
