//! Per-user macOS service management for the resident daemon.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use plist::Value;

const LABEL: &str = "com.octoii.daemon";
const FILENAME: &str = "com.octoii.daemon.plist";
const SERVICE_NOT_FOUND: i32 = 113;

pub struct Status {
    pub plist: PathBuf,
    pub installed: bool,
    pub loaded: bool,
}

pub fn status() -> io::Result<Status> {
    let agent = LaunchAgent::current_user()?;
    let installed = agent.installed_definition()?.is_some();
    Ok(Status {
        plist: agent.plist,
        installed,
        loaded: is_loaded(&agent.service)?,
    })
}

pub fn install(data_dir: &Path, executable: &Path) -> io::Result<()> {
    let agent = LaunchAgent::current_user()?;
    let definition = definition(&executable.canonicalize()?, &data_dir.canonicalize()?)?;
    let installed = agent.installed_definition()?;
    let loaded = is_loaded(&agent.service)?;
    let created = match (installed, loaded) {
        (Some(current), _) if current != definition => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} has different settings. Run octoii daemon uninstall before reinstalling.",
                    agent.plist.display()
                ),
            ));
        }
        (Some(_), true) => return Ok(()),
        (Some(_), false) => false,
        (None, true) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is already loaded. Run octoii daemon uninstall before reinstalling.",
                    agent.service
                ),
            ));
        }
        (None, false) => {
            write_definition(&agent.plist, &definition)?;
            true
        }
    };

    match launchctl("bootstrap", &agent.domain, Some(&agent.plist)) {
        Ok(output) if output.status.success() => Ok(()),
        result => {
            let error = match result {
                Ok(output) => launchctl_error("bootstrap", &agent.domain, &output),
                Err(error) => error,
            };
            match is_loaded(&agent.service) {
                Ok(true) => Ok(()),
                Ok(false) if created => match fs::remove_file(&agent.plist) {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(io::Error::other(format!(
                        "{error}. Failed to remove {}: {cleanup}",
                        agent.plist.display()
                    ))),
                },
                _ => Err(error),
            }
        }
    }
}

pub fn uninstall() -> io::Result<()> {
    let agent = LaunchAgent::current_user()?;
    let installed = agent.installed_definition()?.is_some();
    if is_loaded(&agent.service)? {
        let output = launchctl("bootout", &agent.service, None)?;
        if !output.status.success() && output.status.code() != Some(SERVICE_NOT_FOUND) {
            return Err(launchctl_error("bootout", &agent.service, &output));
        }
    }
    if installed {
        fs::remove_file(&agent.plist)?;
    }
    Ok(())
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
}
