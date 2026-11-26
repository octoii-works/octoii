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

pub struct Status {
    pub plist: PathBuf,
    pub installed: bool,
    pub loaded: bool,
}

pub fn status() -> io::Result<Status> {
    let agent = LaunchAgent::current_user()?;
    let registration = agent.registration()?;
    Ok(registration.status(agent.plist))
}

/// Query the LaunchAgent only when it belongs to this profile or is absent.
pub fn status_for(data_dir: &Path) -> io::Result<Status> {
    let agent = LaunchAgent::current_user()?;
    let registration = agent.registration()?;
    agent.require_profile(&registration, data_dir)?;
    Ok(registration.status(agent.plist))
}

/// Register the LaunchAgent for the next login without interrupting a detached daemon.
pub fn register(data_dir: &Path, executable: &Path) -> io::Result<()> {
    let agent = LaunchAgent::current_user()?;
    let directory = data_dir.canonicalize()?;
    let definition = definition(&executable.canonicalize()?, &directory)?;
    let _lock = agent.lock()?;
    let registration = agent.registration()?;
    agent.require_profile(&registration, &directory)?;
    agent
        .prepare_install(&registration, &definition)
        .map(|_| ())
}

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

/// Remove the LaunchAgent only when it belongs to this profile.
pub fn uninstall_for(data_dir: &Path) -> io::Result<()> {
    let agent = LaunchAgent::current_user()?;
    let _lock = agent.lock()?;
    let registration = agent.registration()?;
    agent.require_profile(&registration, data_dir)?;
    agent.uninstall(registration)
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

impl Registration {
    fn status(self, plist: PathBuf) -> Status {
        Status {
            plist,
            installed: self.definition.is_some(),
            loaded: self.loaded,
        }
    }
}

struct LaunchAgent {
    plist: PathBuf,
    domain: String,
    service: String,
}

impl LaunchAgent {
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

    fn require_profile(&self, registration: &Registration, data_dir: &Path) -> io::Result<()> {
        let Some(definition) = &registration.definition else {
            if registration.loaded {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} is loaded without a matching LaunchAgent file",
                        self.service
                    ),
                ));
            }
            return Ok(());
        };
        let arguments = definition
            .as_dictionary()
            .and_then(|properties| properties.get("ProgramArguments"))
            .and_then(Value::as_array);
        let directory = match arguments.map(Vec::as_slice) {
            Some(
                [
                    Value::String(_),
                    Value::String(flag),
                    Value::String(path),
                    Value::String(command),
                ],
            ) if flag == "--data-dir" && command == "daemon" && Path::new(path).is_absolute() => {
                Path::new(path)
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} does not specify an Octoii daemon profile",
                        self.plist.display()
                    ),
                ));
            }
        };
        if directory != data_dir.canonicalize()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is configured for profile {}",
                    self.plist.display(),
                    directory.display()
                ),
            ));
        }
        Ok(())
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
        "--data-dir".into(),
        path_string(data_dir)?,
        "daemon".into(),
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
        let executable = directory.path().join("App & Tools/octoii");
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
                "--data-dir",
                data_dir.to_str().unwrap(),
                "daemon",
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
        let expected = definition(&profile.join("octoii"), &profile).unwrap();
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
        agent.require_profile(&registered, &profile).unwrap();
        agent.uninstall(registered).unwrap();
        assert!(!plist.exists());
    }

    #[test]
    fn profile_guard_rejects_registration_for_another_profile_or_unknown_loaded_service() {
        let selected = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let agent = LaunchAgent {
            plist: selected.path().join(FILENAME),
            domain: String::new(),
            service: "test/agent".into(),
        };
        let other_profile = other.path().canonicalize().unwrap();
        let other_agent = Registration {
            definition: Some(definition(&other_profile.join("octoii"), &other_profile).unwrap()),
            loaded: true,
        };
        let unmanaged_agent = Registration {
            definition: None,
            loaded: true,
        };
        for registration in [other_agent, unmanaged_agent] {
            assert_eq!(
                agent
                    .require_profile(&registration, selected.path())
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
