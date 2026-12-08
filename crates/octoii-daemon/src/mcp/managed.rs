use std::{
    env,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use octoii_core::SessionId;
use octoii_protocol::{
    config::{McpSandbox, McpServer},
    rpc::SidecarTarget,
};

use super::{McpError, Result};

const EXECUTABLE: &str = "octoii-browser";

pub(crate) fn declaration(
    daemon: Option<&Path>,
    override_path: Option<&Path>,
) -> Option<McpServer> {
    let program = match override_path {
        Some(path) => executable(path),
        None => executable(&daemon?.parent()?.join(EXECUTABLE)),
    }?;
    let spec = McpServer::Stdio {
        command: program.to_str()?.to_owned(),
        args: vec![
            "mcp".into(),
            "--backend".into(),
            "host".into(),
            "--chromium-sandbox".into(),
            "external".into(),
            "--passkey-vault".into(),
            "external".into(),
            "--max-response-bytes".into(),
            "131072".into(),
        ],
        env: Default::default(),
        sandbox: McpSandbox {
            network: true,
            ..McpSandbox::default()
        },
        enabled: true,
    };
    spec.validate().ok()?;
    Some(spec)
}

fn executable(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    let metadata = path.metadata().ok()?;
    if metadata.is_file()
        && (metadata.uid() == 0 || metadata.uid() == nix::unistd::geteuid().as_raw())
        && metadata.mode() & 0o111 != 0
        && metadata.mode() & 0o022 == 0
    {
        return Some(path);
    }
    None
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Scope {
    pub(crate) session: Option<SessionId>,
    pub(crate) target: SidecarTarget,
}

impl Scope {
    pub(super) fn owner(self) -> String {
        self.session
            .map_or_else(|| "operator".to_owned(), |id| id.to_string())
    }

    pub(super) fn arguments(
        self,
        args: &mut Vec<String>,
        scratch: &Path,
    ) -> Result<Option<PathBuf>> {
        args.extend([
            "--owner-session".to_owned(),
            self.owner(),
            "--screenshot-policy".into(),
            "file-only".into(),
        ]);
        for (flag, name) in [
            ("--artifact-dir", "artifacts"),
            ("--download-dir", "downloads"),
            ("--idempotency-store", "idempotency.json"),
        ] {
            let path = scratch.join(name);
            args.push(flag.into());
            args.push(path.to_str().ok_or(McpError::Sandbox)?.to_owned());
        }
        let browser = discover_browser()?;
        if let Some(path) = &browser {
            args.extend([
                "--browser-bin".into(),
                path.to_str().ok_or(McpError::Sandbox)?.into(),
            ]);
        }
        if browser.as_ref().is_none_or(|path| {
            path.ancestors().any(|ancestor| {
                ancestor.file_name() == Some(std::ffi::OsStr::new("Google Chrome.app"))
            })
        }) {
            tracing::debug!(
                "install Chrome Headless Shell or set OCTOII_BROWSER_CHROME_BIN for the managed MCP sandbox"
            );
        }
        Ok(browser)
    }
}

fn discover_browser() -> Result<Option<PathBuf>> {
    if let Some(path) = env::var_os("OCTOII_BROWSER_CHROME_BIN") {
        return executable(Path::new(&path))
            .map(Some)
            .ok_or(McpError::Sandbox);
    }
    let directory = env::var_os("OCTOII_BROWSER_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(target_os = "macos") {
                env::home_dir()
                    .map(|home| home.join("Library/Application Support/octoii-browser/browsers"))
            } else {
                env::var_os("XDG_DATA_HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .or_else(|| env::home_dir().map(|home| home.join(".local/share")))
                    .map(|dir| dir.join("octoii-browser/browsers"))
            }
        });
    Ok(directory
        .as_deref()
        .and_then(installed_browser)
        .or_else(system_browser))
}

fn installed_browser(root: &Path) -> Option<PathBuf> {
    if !root.is_absolute() {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let pointer = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(root.join("current"))
        .ok()?;
    let metadata = pointer.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 4096 || metadata.mode() & 0o022 != 0 {
        return None;
    }
    let mut contents = String::new();
    pointer.take(4097).read_to_string(&mut contents).ok()?;
    let relative = contents.strip_suffix('\n')?;
    if relative.len() >= 4096 || relative.chars().any(|ch| ch.is_control() || ch == '\\') {
        return None;
    }
    let mut parts = relative.split('/');
    if !matches!(parts.next(), Some("chrome" | "headless-shell"))
        || parts.clone().count() < 2
        || parts.any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    executable(&root.join(relative)).filter(|path| path.starts_with(root))
}

fn system_browser() -> Option<PathBuf> {
    let shell = [
        "/usr/bin/chrome-headless-shell",
        "/usr/local/bin/chrome-headless-shell",
        "/opt/homebrew/bin/chrome-headless-shell",
        "/usr/lib/chromium/chromium-headless-shell",
    ];
    let apps = [
        "Google Chrome",
        "Chromium",
        "Brave Browser",
        "Microsoft Edge",
    ];
    shell
        .into_iter()
        .map(PathBuf::from)
        .chain(
            apps.map(|name| {
                PathBuf::from(format!("/Applications/{name}.app/Contents/MacOS/{name}"))
            }),
        )
        .chain(
            [
                "/usr/lib/chromium/chromium",
                "/opt/google/chrome/chrome",
                "/usr/bin/chromium",
                "/usr/local/bin/chromium",
            ]
            .map(PathBuf::from),
        )
        .find_map(|path| executable(&path))
}
