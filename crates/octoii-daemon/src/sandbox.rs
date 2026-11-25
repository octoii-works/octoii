use std::path::Path;

use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};

use crate::Result;

pub(crate) fn executor(workspace: Option<&Path>) -> Result<LocalExecutor> {
    let paths = PathPolicy::new(workspace.map(Path::to_path_buf))?;
    Ok(LocalExecutor::new(paths, sandbox(workspace)))
}

#[cfg(target_os = "linux")]
fn sandbox(workspace: Option<&Path>) -> PlatformSandbox {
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
    PlatformSandbox::Linux {
        landlock,
        seccomp: SeccompPolicy::default(),
    }
}

#[cfg(target_os = "macos")]
fn sandbox(workspace: Option<&Path>) -> PlatformSandbox {
    let mut profile = String::from(
        r#"(version 1) (deny default) (allow process*) (allow sysctl-read)
           (allow file-read* (subpath "/System") (subpath "/usr/lib") (subpath "/usr/bin")
                             (subpath "/bin") (literal "/dev/null") (literal "/dev/urandom"))"#,
    );
    if let Some(path) = workspace {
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
