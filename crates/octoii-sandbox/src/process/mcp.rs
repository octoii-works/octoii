//! Native MCP child setup. Only the exact child image receives credentials.

use std::{
    collections::BTreeMap,
    ffi::{CString, c_char},
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt, net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
};

use zeroize::Zeroizing;

use super::{LocalProcess, above_stdio, check, platform, prepare_child};
use crate::{Result, SandboxError};

const MAX_ARGS: usize = 136;
const MAX_ENV: usize = 68;

const PATH: &str = "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin";

pub struct McpWorkspace {
    pub root: PathBuf,
    pub directory: File,
    pub writable: bool,
}

pub struct McpCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub credentials: BTreeMap<String, Zeroizing<Vec<u8>>>,
    pub scratch: PathBuf,
    pub scratch_directory: File,
    pub workspace: Option<McpWorkspace>,
    pub network: bool,
}

pub struct McpPipes {
    pub child: LocalProcess,
    pub stdout: std::process::ChildStdout,
    pub stdin: std::process::ChildStdin,
}

pub(super) struct Managed<'a> {
    control: UnixStream,
    pub(super) browser: Option<&'a Path>,
}

impl Managed<'_> {
    pub(super) fn browser_runtime(&self) -> Option<&Path> {
        self.browser.map(|binary| {
            let bundle = binary.ancestors().find(|ancestor| {
                ancestor
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        matches!(
                            name,
                            "Google Chrome.app"
                                | "Chromium.app"
                                | "Brave Browser.app"
                                | "Microsoft Edge.app"
                                | "Google Chrome for Testing.app"
                        ) || name.starts_with("chrome-headless-shell-")
                    })
            });
            bundle
                .or_else(|| {
                    binary.parent().filter(|path| {
                        *path == Path::new("/opt/google/chrome")
                            || path.file_name().is_some_and(|name| name == "chromium")
                                && binary.file_name().is_some_and(|name| {
                                    matches!(
                                        name.to_str(),
                                        Some("chromium" | "chromium-headless-shell")
                                    )
                                })
                    })
                })
                .unwrap_or(binary)
        })
    }
}

impl McpCommand {
    pub fn resolve_program(program: &str) -> Result<PathBuf> {
        let candidate = Path::new(program);
        let executable = |path: &Path| {
            path.canonicalize().ok().filter(|path| {
                path.metadata()
                    .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
            })
        };
        let resolved = if candidate.is_absolute() {
            executable(candidate)
        } else if !program.contains('/') && !matches!(program, "" | "." | "..") {
            PATH.split(':')
                .find_map(|dir| executable(&Path::new(dir).join(candidate)))
        } else {
            None
        };
        resolved.ok_or(SandboxError::Invalid(
            "MCP executable not found in the fixed path",
        ))
    }

    pub fn spawn(self) -> Result<McpPipes> {
        self.spawn_inner(None)
    }

    pub fn spawn_managed(mut self, browser: Option<&Path>) -> Result<(McpPipes, UnixStream)> {
        if self.workspace.is_some() || !self.network || !self.credentials.is_empty() {
            return Err(SandboxError::Invalid(
                "managed MCP requires a private networked scratch directory",
            ));
        }
        let metadata = self.scratch_directory.metadata()?;
        if metadata.mode() & 0o777 != 0o700 {
            return Err(SandboxError::Invalid(
                "managed MCP scratch directory must be private",
            ));
        }
        let (local, child) = UnixStream::pair()?;
        let control = above_stdio(child)?;
        self.args
            .extend(["--control-fd".into(), control.as_raw_fd().to_string()]);
        let pipes = self.spawn_inner(Some(Managed { control, browser }))?;
        Ok((pipes, local))
    }

    fn spawn_inner(self, managed: Option<Managed<'_>>) -> Result<McpPipes> {
        validate_directory(&self.scratch, &self.scratch_directory)?;
        if let Some(workspace) = &self.workspace {
            validate_directory(&workspace.root, &workspace.directory)?;
        }
        if !self.program.is_absolute() || !self.program.is_file() {
            return Err(SandboxError::Invalid("MCP requires an absolute executable"));
        }
        let (mut command, isolation) = platform::prepare_mcp(&self, managed.as_ref())?;
        command.args(&self.args).env_clear();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let image = ExecImage::new(&command, &self.scratch, self.credentials, managed.is_some())?;
        let cwd = match self.workspace {
            Some(workspace) => workspace.directory,
            None => self.scratch_directory,
        };
        // SAFETY: this hook issues a single syscall. Run it before isolation
        // so the existing sandbox syscall profile needs no additional grants.
        unsafe { command.pre_exec(disable_core_dumps) };
        prepare_child(
            &mut command,
            isolation,
            Some(cwd),
            false,
            managed.map(|managed| managed.control),
        )?;
        // SAFETY: the closure uses bounded stack arrays and issues only system calls
        // with already allocated arguments. Successful execve never returns.
        unsafe {
            command.pre_exec(move || image.exec());
        }
        let mut child = LocalProcess::spawn(command, None)?;
        let stdout = child.child.stdout.take().expect("piped MCP stdout");
        let stdin = child.child.stdin.take().expect("piped MCP stdin");
        Ok(McpPipes {
            child,
            stdout,
            stdin,
        })
    }
}

fn validate_directory(path: &Path, directory: &File) -> Result<()> {
    let current = path.symlink_metadata()?;
    let opened = directory.metadata()?;
    if !path.is_absolute()
        || !current.is_dir()
        || !opened.is_dir()
        || (current.dev(), current.ino()) != (opened.dev(), opened.ino())
        || path.canonicalize()? != path
    {
        return Err(SandboxError::Invalid("MCP directory identity changed"));
    }
    Ok(())
}

struct ExecImage {
    program: CString,
    argv: Vec<CString>,
    env: Vec<Zeroizing<Vec<u8>>>,
}

impl ExecImage {
    fn new(
        command: &Command,
        scratch: &Path,
        credentials: BTreeMap<String, Zeroizing<Vec<u8>>>,
        managed: bool,
    ) -> Result<Self> {
        let invalid = |_| SandboxError::Invalid("invalid MCP process argument");
        let program = CString::new(command.get_program().as_bytes()).map_err(invalid)?;
        let argv = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|argument| CString::new(argument.as_bytes()).map_err(invalid))
            .collect::<Result<Vec<_>>>()?;
        let tcp_dns = cfg!(target_os = "linux") && managed;
        let defaults = 3 + usize::from(tcp_dns);
        if argv.len() > MAX_ARGS || credentials.len() + defaults > MAX_ENV {
            return Err(SandboxError::Overflow);
        }
        let mut env = Vec::with_capacity(credentials.len() + defaults);
        env.push(variable("PATH", PATH.as_bytes())?);
        env.push(variable("HOME", scratch.as_os_str().as_bytes())?);
        env.push(variable("TMPDIR", scratch.as_os_str().as_bytes())?);
        if tcp_dns {
            env.push(variable("RES_OPTIONS", b"use-vc")?);
        }
        for (key, secret) in credentials {
            if reserved(&key) {
                return Err(SandboxError::Invalid("reserved MCP environment name"));
            }
            env.push(variable(&key, &secret)?);
        }
        Ok(Self { program, argv, env })
    }

    fn exec(&self) -> io::Result<()> {
        let mut argv = [ptr::null::<c_char>(); MAX_ARGS + 1];
        let mut envp = [ptr::null::<c_char>(); MAX_ENV + 1];
        for (pointer, value) in argv.iter_mut().zip(&self.argv) {
            *pointer = value.as_ptr();
        }
        for (pointer, value) in envp.iter_mut().zip(&self.env) {
            *pointer = value.as_ptr().cast();
        }
        // SAFETY: the image owns all NUL-terminated strings and the pointer arrays are terminated.
        unsafe {
            check(libc::execve(
                self.program.as_ptr(),
                argv.as_ptr(),
                envp.as_ptr(),
            ))
        }
    }
}

fn disable_core_dumps() -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: setrlimit reads the initialized limit from the stack.
    unsafe { check(libc::setrlimit(libc::RLIMIT_CORE, &limit)) }
}

fn variable(key: &str, value: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    if key.is_empty()
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || value.contains(&0)
    {
        return Err(SandboxError::Invalid("invalid MCP environment value"));
    }
    let mut entry = Zeroizing::new(Vec::with_capacity(key.len() + value.len() + 2));
    entry.extend_from_slice(key.as_bytes());
    entry.push(b'=');
    entry.extend_from_slice(value);
    entry.push(0);
    Ok(entry)
}

fn reserved(key: &str) -> bool {
    matches!(
        key,
        "HOME" | "PATH" | "PWD" | "TMP" | "TEMP" | "TMPDIR" | "GCONV_PATH" | "GLIBC_TUNABLES"
    ) || ["LD_", "DYLD_", "__XPC_DYLD_", "MALLOC_"]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use std::{
        io::Read as _,
        net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
        time::Duration,
    };

    use super::*;
    use crate::ChildProcess;

    #[test]
    fn network_probe() {
        let Ok(port) = std::env::var("OCTOII_FIXTURE_PORT") else {
            return;
        };
        let allowed = std::env::var("OCTOII_FIXTURE_NETWORK").unwrap() == "yes";
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port.parse().unwrap());
        let result = TcpStream::connect_timeout(&address.into(), Duration::from_secs(1));
        assert_eq!(result.is_ok(), allowed);
    }

    #[test]
    fn native_mcp_network_requires_the_explicit_grant() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        for network in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let scratch = directory.path().canonicalize().unwrap();
            let credential = |value: &str| Zeroizing::new(value.as_bytes().to_vec());
            let McpPipes {
                mut child,
                mut stdout,
                stdin,
            } = McpCommand {
                program: std::env::current_exe().unwrap().canonicalize().unwrap(),
                args: vec![
                    "--exact".into(),
                    "process::mcp::tests::network_probe".into(),
                    "--nocapture".into(),
                ],
                credentials: BTreeMap::from([
                    ("OCTOII_FIXTURE_PORT".into(), credential(&port)),
                    (
                        "OCTOII_FIXTURE_NETWORK".into(),
                        credential(if network { "yes" } else { "no" }),
                    ),
                ]),
                scratch_directory: File::open(&scratch).unwrap(),
                scratch,
                workspace: None,
                network,
            }
            .spawn()
            .unwrap();
            drop(stdin);
            let mut output = String::new();
            stdout.read_to_string(&mut output).unwrap();
            assert_eq!(child.wait().unwrap().code, Some(0), "{output}");
            assert!(output.contains("1 passed"), "{output}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn managed_linux_probe() {
        use std::{
            fs,
            io::Write,
            os::{fd::FromRawFd, unix::fs::PermissionsExt},
        };
        let Ok(probe) = std::env::var("OCTOII_MANAGED_PROBE") else {
            return;
        };
        let (fd, port) = probe.split_once(':').unwrap();
        let (fd, port) = (fd.parse().unwrap(), port.parse().unwrap());
        // SAFETY: the launcher transfers this exact live endpoint to the fixture.
        let mut control = unsafe { UnixStream::from_raw_fd(fd) };
        let scratch = std::env::current_dir().unwrap();
        let file = scratch.join("probe.txt");
        fs::write(&file, "fixture").unwrap();
        assert!(fs::set_permissions(file, fs::Permissions::from_mode(0o644)).is_err());
        assert!(std::os::unix::net::UnixListener::bind(scratch.join("forbidden.sock")).is_err());
        assert!(UnixStream::pair().is_ok());
        assert!(fs::read_dir("/proc/self/fd").is_ok());
        assert!(fs::read("/proc/self/environ").is_err());
        assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).is_ok());
        assert_eq!(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        // SAFETY: signal zero only checks the process boundary.
        assert_eq!(unsafe { libc::kill(libc::getppid(), 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
        control.write_all(b"isolated").unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn managed_linux_limits_proc_network_and_local_sockets() {
        let directory = tempfile::tempdir().unwrap();
        let scratch = directory.path().canonicalize().unwrap();
        let (mut peer, control) = UnixStream::pair().unwrap();
        let control = above_stdio(control).unwrap();
        let blocked_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let probe = format!(
            "{}:{}",
            control.as_raw_fd(),
            blocked_port.local_addr().unwrap().port()
        );
        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        let result = McpCommand {
            program,
            args: vec![
                "--exact".into(),
                "process::mcp::tests::managed_linux_probe".into(),
            ],
            credentials: BTreeMap::from([(
                "OCTOII_MANAGED_PROBE".into(),
                Zeroizing::new(probe.into_bytes()),
            )]),
            scratch_directory: File::open(&scratch).unwrap(),
            scratch,
            workspace: None,
            network: true,
        }
        .spawn_inner(Some(Managed {
            control,
            browser: None,
        }));
        let McpPipes {
            mut child,
            mut stdout,
            stdin,
        } = match result {
            Err(SandboxError::Unsupported(message)) if message.contains("Landlock") => return,
            result => result.unwrap(),
        };
        drop(stdin);
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut response = [0; 8];
        let result = peer.read_exact(&mut response);
        let mut output = String::new();
        stdout.read_to_string(&mut output).unwrap();
        assert_eq!(child.wait().unwrap().code, Some(0), "{output}");
        result.unwrap();
        assert_eq!(&response, b"isolated");
    }
}
