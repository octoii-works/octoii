//! Shared build and executable identities for the packaged programs.

pub const BUILD_VERSION: &str = match option_env!("OCTOII_BUILD_RELEASE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

pub const CLI_EXECUTABLE: &str = "octoii";
pub const CLI_MANIFEST: &str = "cli-manifest.json";
pub const DAEMON_MANIFEST: &str = "daemon-manifest.json";
pub const DAEMON_EXECUTABLE: &str = "octoii-daemon";
pub const LINUX_UNLOCK_SOCKET: &str = "daemon-unlock.sock";

/// One-time resident-side initialization in a freshly provisioned macOS profile.
pub const INIT_PROFILE_ENTRY: &str = "__init-profile";
