use std::path::Path;

use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};

use crate::Result;

pub(crate) fn executor(workspace: Option<&Path>) -> Result<LocalExecutor> {
    configure(workspace, None)
}

pub(crate) fn executor_with_capture(workspace: &Path, capture: &Path) -> Result<LocalExecutor> {
    configure(Some(workspace), Some(capture))
}

fn configure(workspace: Option<&Path>, capture: Option<&Path>) -> Result<LocalExecutor> {
    let paths = PathPolicy::new(workspace.map(Path::to_path_buf))?;
    Ok(LocalExecutor::new(paths, sandbox(workspace, capture)))
}

#[cfg(target_os = "linux")]
fn sandbox(workspace: Option<&Path>, capture: Option<&Path>) -> PlatformSandbox {
    use siphon_sandbox::{LandlockAccess, LandlockRule, SeccompPolicy};

    let mut landlock: Vec<_> = ["/usr/bin", "/usr/lib", "/lib", "/lib64", "/bin"]
        .into_iter()
        .filter_map(|path| Path::new(path).canonicalize().ok())
        .map(|path| LandlockRule {
            path,
            access: LandlockAccess::ReadExecute,
        })
        .collect();
    for path in ["/etc/ld.so.cache", "/etc/localtime"] {
        let path = std::path::PathBuf::from(path);
        if path.exists() {
            landlock.push(LandlockRule {
                path,
                access: LandlockAccess::Read,
            });
        }
    }
    if let Some(path) = workspace {
        landlock.push(LandlockRule {
            path: path.into(),
            access: LandlockAccess::ReadWriteExecute,
        });
    }
    if let Some(path) = capture {
        landlock.push(LandlockRule {
            path: path.into(),
            access: LandlockAccess::ReadWrite,
        });
    }
    PlatformSandbox::Linux {
        landlock,
        seccomp: SeccompPolicy::default(),
    }
}

#[cfg(target_os = "macos")]
fn sandbox(workspace: Option<&Path>, capture: Option<&Path>) -> PlatformSandbox {
    let mut profile = String::from(
        r#"(version 1) (deny default) (allow process*) (allow sysctl-read)
           (allow file-read* (literal "/") (literal "/private/var/select/sh")
                             (subpath "/System/Library") (subpath "/System/Cryptexes/OS")
                             (subpath "/System/Volumes/Preboot/Cryptexes/OS")
                             (subpath "/usr/lib") (subpath "/usr/bin") (subpath "/bin")
                             (literal "/dev/urandom"))
           (allow file-read* file-write-data (literal "/dev/null"))"#,
    );
    for path in workspace.into_iter().chain(capture) {
        use std::fmt::Write;

        let quoted = path
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        write!(
            profile,
            r#" (allow file-read* file-write* (subpath "{quoted}"))"#
        )
        .expect("writing to String cannot fail");
    }
    PlatformSandbox::Seatbelt { profile }
}

pub(crate) fn unrestricted() -> Result<LocalExecutor> {
    Ok(LocalExecutor::new(
        PathPolicy::new([std::path::PathBuf::from("/")])?,
        PlatformSandbox::None,
    ))
}
