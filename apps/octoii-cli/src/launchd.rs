//! Per-user macOS service management for the resident daemon.

use std::{
    fs, io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use plist::Value;

const LABEL: &str = "com.octoii.daemon";
const FILENAME: &str = "com.octoii.daemon.plist";
const LOCK_FILENAME: &str = ".com.octoii.daemon.lock";
const SERVICE_NOT_FOUND: i32 = 113;

pub fn install(data_dir: &Path, executable: &Path) -> io::Result<()> {
    let agent = LaunchAgent::current_user()?;
    let definition = definition(&executable.canonicalize()?, &data_dir.canonicalize()?)?;
    let _lock = agent.lock()?;
    let registration = agent.registration()?;
    let preparation = agent.prepare_install(&registration, &definition)?;
    if registration.loaded {
        return Ok(());
    }

    match launchctl("bootstrap", &agent.domain, Some(&agent.plist)) {
        Ok(output) if output.status.success() => Ok(()),
        result => {
            let error = match result {
                Ok(output) => launchctl_error("bootstrap", &agent.domain, &output),
                Err(error) => error,
            };
            match is_loaded(&agent.service) {
                Ok(true) => Ok(()),
                Ok(false) if preparation == InstallPreparation::Created => {
                    match fs::remove_file(&agent.plist) {
                        Ok(()) => Err(error),
                        Err(cleanup) => Err(io::Error::other(format!(
                            "{error}. Failed to remove {}: {cleanup}",
                            agent.plist.display()
                        ))),
                    }
                }
                _ => Err(error),
            }
        }
    }
}

pub fn uninstall() -> io::Result<()> {
    let agent = LaunchAgent::current_user()?;
    let _lock = agent.lock()?;
    let registration = agent.registration()?;
    agent.uninstall(registration)
}

pub(crate) fn manages(data_dir: &Path) -> io::Result<bool> {
    let agent = LaunchAgent::current_user()?;
    let definition = agent.installed_definition()?;
    let directory = data_dir.canonicalize()?;
    Ok(definition
        .as_ref()
        .is_some_and(|value| profile_matches(value, &directory)))
}

pub(crate) fn start(data_dir: &Path) -> io::Result<bool> {
    let agent = LaunchAgent::current_user()?;
    if !manages(data_dir)? {
        return Ok(false);
    }
    let _lock = agent.lock()?;
    let registration = agent.registration()?;
    let directory = data_dir.canonicalize()?;
    require_profile(&registration, &directory)?;
    if !registration.loaded {
        agent.load()?;
    }
    Ok(true)
}

pub(crate) fn restart(data_dir: &Path) -> io::Result<()> {
    let agent = LaunchAgent::current_user()?;
    let _lock = agent.lock()?;
    let registration = agent.registration()?;
    require_profile(&registration, &data_dir.canonicalize()?)?;
    agent.stop(&registration)?;
    agent.load()
}

pub(crate) fn stop(data_dir: &Path) -> io::Result<()> {
    let agent = LaunchAgent::current_user()?;
    let _lock = agent.lock()?;
    let registration = agent.registration()?;
    require_profile(&registration, &data_dir.canonicalize()?)?;
    agent.stop(&registration)
}

fn require_profile(registration: &Registration, directory: &Path) -> io::Result<()> {
    if registration
        .definition
        .as_ref()
        .is_some_and(|value| profile_matches(value, directory))
    {
        Ok(())
    } else {
        Err(io::Error::other(
            "This profile has no matching daemon service registration",
        ))
    }
}

fn profile_matches(value: &Value, directory: &Path) -> bool {
    let Some(arguments) = value
        .as_dictionary()
        .and_then(|properties| properties.get("ProgramArguments"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return false;
    };
    let [executable, command, option, profile] = arguments else {
        return false;
    };
    executable
        .as_string()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .and_then(Path::file_name)
        == Some(std::ffi::OsStr::new(
            octoii_protocol::release::DAEMON_EXECUTABLE,
        ))
        && option.as_string() == Some("--data-dir")
        && command.as_string() == Some("serve")
        && profile.as_string().map(Path::new) == Some(directory)
}

#[derive(Debug, PartialEq, Eq)]
enum InstallPreparation {
    Existing,
    Created,
}

struct Registration {
    definition: Option<Value>,
    loaded: bool,
}

struct LaunchAgent {
    plist: PathBuf,
    domain: String,
    service: String,
}

impl LaunchAgent {
    fn load(&self) -> io::Result<()> {
        let result = launchctl("bootstrap", &self.domain, Some(&self.plist))?;
        if result.status.success() {
            Ok(())
        } else {
            Err(launchctl_error("bootstrap", &self.domain, &result))
        }
    }

    fn stop(&self, registration: &Registration) -> io::Result<()> {
        if registration.loaded {
            let result = launchctl("bootout", &self.service, None)?;
            if !result.status.success() {
                return Err(launchctl_error("bootout", &self.service, &result));
            }
        }
        Ok(())
    }

    fn current_user() -> io::Result<Self> {
        let home = std::env::home_dir()
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "could not find the user's home directory",
                )
            })?;
        let domain = format!("gui/{}", nix::unistd::geteuid());
        Ok(Self {
            plist: home.join("Library/LaunchAgents").join(FILENAME),
            service: format!("{domain}/{LABEL}"),
            domain,
        })
    }

    fn installed_definition(&self) -> io::Result<Option<Value>> {
        match fs::symlink_metadata(&self.plist) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} must be a regular file", self.plist.display()),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let definition = Value::from_file(&self.plist).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot read {}: {error}", self.plist.display()),
            )
        })?;
        let label = definition
            .as_dictionary()
            .and_then(|properties| properties.get("Label"))
            .and_then(Value::as_string);
        if label != Some(LABEL) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} does not have label {LABEL}", self.plist.display()),
            ));
        }
        Ok(Some(definition))
    }

    fn lock(&self) -> io::Result<fs::File> {
        // A stable inode serializes profile checks and mutations across the CLI and desktop.
        let path = self.plist.with_file_name(LOCK_FILENAME);
        fs::create_dir_all(path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing LaunchAgents directory",
            )
        })?)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        file.lock()?;
        Ok(file)
    }

    fn registration(&self) -> io::Result<Registration> {
        Ok(Registration {
            definition: self.installed_definition()?,
            loaded: is_loaded(&self.service)?,
        })
    }

    fn prepare_install(
        &self,
        registration: &Registration,
        definition: &Value,
    ) -> io::Result<InstallPreparation> {
        match (&registration.definition, registration.loaded) {
            (Some(current), _) if current != definition => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} has different settings. Run octoii daemon uninstall before reinstalling.",
                    self.plist.display()
                ),
            )),
            (Some(_), _) => Ok(InstallPreparation::Existing),
            (None, true) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is already loaded. Run octoii daemon uninstall before reinstalling.",
                    self.service
                ),
            )),
            (None, false) => {
                write_definition(&self.plist, definition)?;
                Ok(InstallPreparation::Created)
            }
        }
    }

    fn uninstall(self, registration: Registration) -> io::Result<()> {
        if registration.loaded {
            let output = launchctl("bootout", &self.service, None)?;
            if !output.status.success() && output.status.code() != Some(SERVICE_NOT_FOUND) {
                return Err(launchctl_error("bootout", &self.service, &output));
            }
        }
        if registration.definition.is_some() {
            fs::remove_file(self.plist)?;
        }
        Ok(())
    }
}

fn definition(executable: &Path, data_dir: &Path) -> io::Result<Value> {
    fn path_string(path: &Path) -> io::Result<String> {
        path.to_str()
            .filter(|_| path.is_absolute())
            .map(str::to_owned)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} must be an absolute UTF-8 path", path.display()),
                )
            })
    }
    let arguments = [
        path_string(executable)?,
        "serve".into(),
        "--data-dir".into(),
        path_string(data_dir)?,
    ];
    Ok(Value::Dictionary(
        [
            ("Label", Value::String(LABEL.into())),
            (
                "ProgramArguments",
                Value::Array(arguments.into_iter().map(Value::String).collect()),
            ),
            ("RunAtLoad", Value::Boolean(true)),
            ("KeepAlive", Value::Boolean(true)),
        ]
        .into_iter()
        .collect(),
    ))
}

fn write_definition(path: &Path, definition: &Value) -> io::Result<()> {
    let directory = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing LaunchAgents directory",
        )
    })?;
    fs::create_dir_all(directory)?;
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    definition
        .to_writer_xml(&mut staged)
        .map_err(io::Error::other)?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    Ok(())
}

fn is_loaded(service: &str) -> io::Result<bool> {
    let output = launchctl("print", service, None)?;
    if output.status.success() {
        return Ok(true);
    }
    if output.status.code() == Some(SERVICE_NOT_FOUND) {
        return Ok(false);
    }
    Err(launchctl_error("print", service, &output))
}

fn launchctl(operation: &str, target: &str, path: Option<&Path>) -> io::Result<Output> {
    let mut command = Command::new("/bin/launchctl");
    command.args([operation, target]);
    if let Some(path) = path {
        command.arg(path);
    }
    command.output()
}

fn launchctl_error(operation: &str, target: &str, output: &Output) -> io::Error {
    io::Error::other(format!(
        "launchctl {operation} {target} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_contains_absolute_program_and_data_arguments() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("App & Tools/octoii-daemon");
        let data_dir = directory.path().join("profile <1>");
        let plist = directory.path().join("LaunchAgents").join(FILENAME);
        let expected = definition(&executable, &data_dir).unwrap();
        write_definition(&plist, &expected).unwrap();
        let agent = LaunchAgent {
            plist: plist.clone(),
            domain: String::new(),
            service: String::new(),
        };
        let parsed = agent.installed_definition().unwrap().unwrap();
        assert_eq!(parsed, expected);
        let properties = parsed.as_dictionary().unwrap();
        assert_eq!(properties["Label"].as_string(), Some(LABEL));
        assert_eq!(properties["RunAtLoad"].as_boolean(), Some(true));
        assert_eq!(properties["KeepAlive"].as_boolean(), Some(true));
        let arguments: Vec<_> = properties["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_string().unwrap())
            .collect();
        assert_eq!(
            arguments,
            [
                executable.to_str().unwrap(),
                "serve",
                "--data-dir",
                data_dir.to_str().unwrap(),
            ]
        );
        assert_eq!(
            write_definition(&plist, &expected).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(Value::from_file(&plist).unwrap(), expected);
    }

    #[test]
    fn prepare_writes_the_registration_for_a_later_login() {
        let directory = tempfile::tempdir().unwrap();
        let plist = directory.path().join("LaunchAgents").join(FILENAME);
        let agent = LaunchAgent {
            plist: plist.clone(),
            domain: String::new(),
            service: String::new(),
        };
        let profile = directory.path().canonicalize().unwrap();
        let expected = definition(
            &profile.join(octoii_protocol::release::DAEMON_EXECUTABLE),
            &profile,
        )
        .unwrap();
        let absent = Registration {
            definition: None,
            loaded: false,
        };
        assert_eq!(
            agent.prepare_install(&absent, &expected).unwrap(),
            InstallPreparation::Created
        );
        let registered = Registration {
            definition: agent.installed_definition().unwrap(),
            loaded: false,
        };
        assert_eq!(
            agent.prepare_install(&registered, &expected).unwrap(),
            InstallPreparation::Existing
        );
        agent.uninstall(registered).unwrap();
        assert!(!plist.exists());
    }

    #[test]
    fn install_rejects_registration_for_another_profile_or_unknown_loaded_service() {
        let selected = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let agent = LaunchAgent {
            plist: selected.path().join(FILENAME),
            domain: String::new(),
            service: "test/agent".into(),
        };
        let other_profile = other.path().canonicalize().unwrap();
        let other_agent = Registration {
            definition: Some(
                definition(
                    &other_profile.join(octoii_protocol::release::DAEMON_EXECUTABLE),
                    &other_profile,
                )
                .unwrap(),
            ),
            loaded: true,
        };
        let unmanaged_agent = Registration {
            definition: None,
            loaded: true,
        };
        let definition = definition(
            &selected
                .path()
                .join(octoii_protocol::release::DAEMON_EXECUTABLE),
            selected.path(),
        )
        .unwrap();
        for registration in [other_agent, unmanaged_agent] {
            assert_eq!(
                agent
                    .prepare_install(&registration, &definition)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
        }
    }

    #[test]
    fn launch_agent_mutations_share_one_lock_file() {
        let directory = tempfile::tempdir().unwrap();
        let agent = LaunchAgent {
            plist: directory.path().join(FILENAME),
            domain: String::new(),
            service: String::new(),
        };
        let lock = agent.lock().unwrap();
        let contender = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.path().join(LOCK_FILENAME))
            .unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(lock);
        contender.try_lock().unwrap();
    }
}
