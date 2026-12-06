use std::{
    env,
    ffi::OsString,
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::PermissionsExt, net::UnixStream as StdStream},
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use nix::libc;
use octoii_core::browser::BrowserError;
use tokio::{
    net::UnixStream,
    process::{Child, Command},
    time::timeout,
};

use super::pipe::Pipe;
use crate::manager::host_chrome_cleanup::ProfileLease;

const NAMES: &[&str] = &[
    "chromium",
    "chromium-browser",
    "google-chrome-stable",
    "google-chrome",
    "chrome",
];
const APP_PATHS: &[&str] = &[
    "Google Chrome.app/Contents/MacOS/Google Chrome",
    "Chromium.app/Contents/MacOS/Chromium",
];

fn executable(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

pub(super) fn discover() -> Option<PathBuf> {
    if let Some(configured) = env::var_os("OCTOII_CHROME_BIN") {
        let path = PathBuf::from(configured);
        return (path.is_absolute() && executable(&path)).then_some(path);
    }
    let path = env::var_os("PATH").unwrap_or_default();
    if let Some(candidate) = env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .flat_map(|directory| NAMES.iter().map(move |name| directory.join(name)))
        .find(|candidate| executable(candidate))
    {
        return Some(candidate);
    }
    if cfg!(target_os = "macos") {
        return APP_PATHS
            .iter()
            .map(|app| Path::new("/Applications").join(app))
            .chain(env::home_dir().into_iter().flat_map(|home| {
                APP_PATHS
                    .iter()
                    .map(move |app| home.join("Applications").join(app))
            }))
            .find(|candidate| executable(candidate));
    }
    None
}

pub(super) struct Process {
    child: Child,
    _profile: ProfileLease,
}

impl Process {
    pub(super) fn start(
        executable: &Path,
        scoped_proxy: Option<std::net::SocketAddr>,
    ) -> Result<(Self, Pipe), BrowserError> {
        let profile = ProfileLease::create().map_err(launch_error)?;
        let (host_write, browser_read) = StdStream::pair().map_err(launch_error)?;
        let (host_read, browser_write) = StdStream::pair().map_err(launch_error)?;
        host_write.set_nonblocking(true).map_err(launch_error)?;
        host_read.set_nonblocking(true).map_err(launch_error)?;
        let input = duplicate(&browser_read).map_err(launch_error)?;
        let output = duplicate(&browser_write).map_err(launch_error)?;
        let mut command = Command::new(executable);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", profile.path())
            .env("CFFIXED_USER_HOME", profile.path());
        command.args([
            "--headless",
            "--remote-debugging-pipe",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-sync",
            "--disable-extensions",
            "--disable-crash-reporter",
            "--disable-breakpad",
            "--disable-domain-reliability",
            "--disable-session-crashed-bubble",
            "--disable-search-engine-choice-screen",
            "--no-service-autorun",
        ]);
        if cfg!(target_os = "macos") {
            // Linux Chromium aborts CDP navigation with the Crashpad testing switch.
            command.args(["--use-mock-keychain", "--disable-crashpad-for-testing"]);
        } else {
            command.args(["--password-store=basic", "--ozone-platform=headless"]);
        }
        let mut user_data = OsString::from("--user-data-dir=");
        user_data.push(profile.path().as_os_str());
        command.arg(user_data);
        if let Some(proxy) = scoped_proxy {
            command.arg(format!("--proxy-server=http://{proxy}"));
            command.args([
                "--proxy-bypass-list=<-loopback>",
                "--disable-quic",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
            ]);
        }
        command
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        // SAFETY: Only async-signal-safe descriptor transforms run between fork
        // and exec. The original descriptors are CLOEXEC and cannot alias 3/4.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(input.as_raw_fd(), 3) < 0 || libc::dup2(output.as_raw_fd(), 4) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(launch_error)?;
        drop(command);
        let mut process = Self {
            child,
            _profile: profile,
        };
        let pid = process
            .child
            .id()
            .ok_or_else(|| BrowserError::Driver("Chromium child is unavailable".into()))?;
        process._profile.note_child(pid).map_err(launch_error)?;
        let pipe = Pipe::new(
            UnixStream::from_std(host_read).map_err(launch_error)?,
            UnixStream::from_std(host_write).map_err(launch_error)?,
        );
        Ok((process, pipe))
    }

    pub(super) async fn reap(&mut self) -> Result<(), BrowserError> {
        match timeout(Duration::from_secs(3), self.child.wait()).await {
            Ok(status) => {
                status.map_err(launch_error)?;
            }
            Err(_) => {
                self.kill_group();
                timeout(Duration::from_secs(2), self.child.wait())
                    .await
                    .map_err(|_| BrowserError::Driver("Chromium shutdown timed out".into()))?
                    .map_err(launch_error)?;
            }
        }
        Ok(())
    }

    fn kill_group(&mut self) {
        if let Some(pid) = self.child.id().and_then(|id| i32::try_from(id).ok()) {
            // SAFETY: We created the group and still own its unreaped leader.
            // An exited and reaped child has no ID, so it cannot be reused here.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill_group();
    }
}

fn duplicate(stream: &StdStream) -> io::Result<OwnedFd> {
    // SAFETY: The source descriptor is live and fcntl yields fresh ownership.
    let fd = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn launch_error(error: io::Error) -> BrowserError {
    BrowserError::Driver(format!(
        "could not start or reap isolated Chromium ({})",
        error.kind()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn private_pipe_eof_reaps_real_chromium_without_a_signal() {
        let Some(executable) = discover() else { return };
        let (mut process, mut pipe) = Process::start(&executable, None).unwrap();
        let directory = process._profile.path().to_path_buf();
        assert!(directory.is_dir());
        assert!(
            pipe.call(None, "Browser.getVersion", json!({}))
                .await
                .is_ok()
        );
        drop(pipe); // Kernel does the same on daemon SIGKILL.
        let status = timeout(Duration::from_secs(10), process.child.wait())
            .await
            .expect("Chromium must exit on private pipe EOF")
            .unwrap();
        assert!(
            status.success(),
            "headless Chromium did not shut down cleanly"
        );
        drop(process);
        assert!(!directory.exists());
    }
}
