//! Per-user Linux resident service registration.

use std::{
    fs, io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};

const UNIT: &str = "octoii-daemon.service";
const KEY_FILE: &str = "daemon-profile-key.cred";
const KEY_ID: &str = "octoii-profile-key";

/// Makes a new profile recoverable before initialization writes its first encrypted record.
#[cfg(target_os = "linux")]
pub(super) fn stage_key(profile: &Path, sealed: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(profile)?;
    let metadata = fs::symlink_metadata(profile)?;
    if !metadata.is_dir()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "bootstrap profile directory must be private",
        ));
    }
    for name in [
        octoii_runtime::profile::IDENTITY_FILE,
        octoii_runtime::profile::AUTHORITY_FILE,
    ] {
        match fs::symlink_metadata(profile.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "bootstrap requires a new profile",
                ));
            }
        }
    }
    publish(&profile.join(KEY_FILE), sealed)
}

pub(super) fn install(profile: &Path, executable: &Path, sealed: Option<&[u8]>) -> io::Result<()> {
    let profile = profile.canonicalize()?;
    let executable = executable.canonicalize()?;
    let service = Service::current()?;
    let _lock = service.lock()?;
    let definition = definition(&profile, &executable, sealed.is_some())?;
    let unit_exists = service.check_definition(&definition)?;
    ensure_linger()?;
    let credential = profile.join(KEY_FILE);
    let key_created = if let Some(sealed) = sealed {
        if !credential.try_exists()? {
            publish(&credential, sealed)?;
            true
        } else {
            regular_owned(&credential)?;
            false
        }
    } else {
        false
    };
    if !unit_exists && let Err(error) = publish(&service.unit, definition.as_bytes()) {
        if key_created {
            let _ = fs::remove_file(&credential);
        }
        return Err(error);
    }
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", UNIT])?;
    Ok(())
}

pub(super) fn uninstall(profile: &Path) -> io::Result<()> {
    let service = Service::current()?;
    let _lock = service.lock()?;
    let installed = service.installed()?;
    if let Some(installed) = installed {
        let profile = profile.canonicalize()?;
        let marker = format!("# Octoii profile {}", quote(&profile)?);
        if !installed.lines().any(|line| line == marker) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the service belongs to a different profile",
            ));
        }
        systemctl(&["disable", "--now", UNIT])?;
        fs::remove_file(&service.unit)?;
        systemctl(&["daemon-reload"])?;
        if installed
            .lines()
            .any(|line| line.starts_with("LoadCredentialEncrypted="))
        {
            let credential = profile.join(KEY_FILE);
            if credential.try_exists()? {
                regular_owned(&credential)?;
                fs::remove_file(credential)?;
            }
        }
    }
    Ok(())
}

pub(super) fn start(profile: &Path) -> io::Result<bool> {
    control(profile, "start")
}

pub(super) fn stop(profile: &Path) -> io::Result<()> {
    if !control(profile, "stop")? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "this profile has no matching daemon service registration",
        ));
    }
    Ok(())
}

fn control(profile: &Path, action: &str) -> io::Result<bool> {
    let service = Service::current()?;
    let _lock = service.lock()?;
    let Some(installed) = service.installed()? else {
        return Ok(false);
    };
    let profile = profile.canonicalize()?;
    let marker = format!("# Octoii profile {}", quote(&profile)?);
    if installed.lines().next() != Some(marker.as_str()) {
        return Ok(false);
    }
    let executable = octoii_protocol::release::DAEMON_EXECUTABLE;
    let endpoint = format!("/{executable}\" serve --data-dir {}", quote(&profile)?);
    if !installed.lines().any(|line| {
        line.starts_with("ExecStart=:\"/")
            && line
                .strip_suffix(" --systemd-credential")
                .unwrap_or(line)
                .ends_with(&endpoint)
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the profile does not have a current daemon service definition",
        ));
    }
    systemctl(&[action, UNIT])?;
    Ok(true)
}

pub(super) fn status(profile: &Path) -> io::Result<()> {
    let service = Service::current()?;
    if let Some(definition) = service.installed()? {
        let marker = profile
            .canonicalize()
            .ok()
            .and_then(|path| quote(&path).ok());
        if marker.is_some_and(|quoted| {
            definition
                .lines()
                .any(|line| line.strip_prefix("# Octoii profile ") == Some(&quoted))
        }) {
            let status = systemctl(&[
                "show",
                UNIT,
                "--property=LoadState",
                "--property=ActiveState",
                "--property=SubState",
                "--property=UnitFileState",
            ])?;
            print!("{}", String::from_utf8_lossy(&status.stdout));
        } else {
            println!("Resident service belongs to a different profile");
        }
    } else {
        println!("Resident service is not installed");
    }
    Ok(())
}

struct Service {
    unit: PathBuf,
}

impl Service {
    fn current() -> io::Result<Self> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| std::env::home_dir().map(|home| home.join(".config")))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "no user configuration directory")
            })?;
        Ok(Self {
            unit: config.join("systemd/user").join(UNIT),
        })
    }

    fn lock(&self) -> io::Result<fs::File> {
        let path = self.unit.with_file_name(".octoii-daemon.lock");
        fs::create_dir_all(path.parent().expect("service lock has a parent"))?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)?;
        lock.lock()?;
        Ok(lock)
    }

    fn installed(&self) -> io::Result<Option<String>> {
        match regular_owned(&self.unit) {
            Ok(()) => fs::read_to_string(&self.unit).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn check_definition(&self, expected: &str) -> io::Result<bool> {
        match self.installed()? {
            Some(existing) if existing == expected => Ok(true),
            Some(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a different resident service already exists",
            )),
            None => Ok(false),
        }
    }
}

fn regular_owned(path: &Path) -> io::Result<()> {
    let info = fs::symlink_metadata(path)?;
    if !info.is_file() || info.uid() != nix::unistd::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "service record must be a regular file owned by this user",
        ));
    }
    Ok(())
}

fn publish(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let directory = path.parent().expect("service record has a parent");
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    staged.write_all(contents)?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    fs::File::open(directory)?.sync_all()
}

fn checked(program: &str, args: &[&str]) -> io::Result<Output> {
    let output = Command::new(program).args(args).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{program} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output)
}

fn systemctl(args: &[&str]) -> io::Result<Output> {
    let mut user_args = vec!["--user", "--no-ask-password"];
    user_args.extend_from_slice(args);
    checked("/usr/bin/systemctl", &user_args)
}

fn ensure_linger() -> io::Result<()> {
    let uid = nix::unistd::geteuid().to_string();
    let verify = || {
        checked(
            "/usr/bin/loginctl",
            &["show-user", &uid, "--property=Linger", "--value"],
        )
        .map(|status| String::from_utf8_lossy(&status.stdout).trim() == "yes")
    };
    if !verify()? {
        checked(
            "/usr/bin/loginctl",
            &["--no-ask-password", "enable-linger", &uid],
        )?;
    }
    if !verify()? {
        return Err(io::Error::other("the user manager requires Linger=yes"));
    }
    Ok(())
}

fn unit_path(path: &Path) -> io::Result<String> {
    let path = path
        .to_str()
        .filter(|value| path.is_absolute() && !value.chars().any(char::is_control))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute UTF-8 service path",
            )
        })?;
    Ok(path.replace('%', "%%"))
}

fn quote(path: &Path) -> io::Result<String> {
    Ok(format!(
        r#""{}""#,
        unit_path(path)?.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn definition(profile: &Path, executable: &Path, encrypted: bool) -> io::Result<String> {
    let profile_arg = quote(profile)?;
    let executable = quote(executable)?;
    let startup = if encrypted {
        " --systemd-credential"
    } else {
        ""
    };
    let mut unit = format!(
        "# Octoii profile {profile_arg}\n[Unit]\nDescription=Octoii daemon\n\n[Service]\nType=simple\nExecStart=:{executable} serve --data-dir {profile_arg}{startup}\nRestart=on-failure\nKillMode=process\nUMask=0077\n"
    );
    if encrypted {
        unit.push_str(&format!(
            "LoadCredentialEncrypted={KEY_ID}:{}\n",
            unit_path(&profile.join(KEY_FILE))?
        ));
    }
    unit.push_str("\n[Install]\nWantedBy=default.target\n");
    Ok(unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_keeps_procs_and_places_only_encrypted_credential_paths() {
        let profile = Path::new("/home/Name & \"Tools\"/$repo%test");
        let binary = Path::new("/opt/My bin/octoii-daemon");
        let manual = definition(profile, binary, false).unwrap();
        assert!(manual.contains("KillMode=process\n"));
        assert!(manual.contains("Restart=on-failure\n"));
        assert!(manual.contains(r#"ExecStart=:"/opt/My bin/octoii-daemon" serve --data-dir "/home/Name & \"Tools\"/$repo%%test""#));
        assert!(!manual.contains("Credential"));
        let automatic = definition(profile, binary, true).unwrap();
        assert!(automatic.contains(" --systemd-credential\n"));
        assert!(automatic.contains(r#"LoadCredentialEncrypted=octoii-profile-key:/home/Name & "Tools"/$repo%%test/daemon-profile-key.cred"#));
        assert!(definition(Path::new("/path\n[Service]"), binary, false).is_err());
    }
}
