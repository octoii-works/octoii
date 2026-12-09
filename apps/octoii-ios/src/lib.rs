//! Octara's generated iOS launcher calls `startup` on the UIKit main thread.

use std::sync::Arc;

use octara::AppDefinition;
use octoii_host::app::AppHost;

/// Fixture-backed entry used by the Octara bundler.
pub fn startup() -> AppDefinition {
    octoii_ui::AppShell::fixture()
        .expect("start Octoii fixture")
        .with_platform(octoii_ui::ShellPlatform::Mobile)
        .definition()
}

/// Assemble the same native surface with a caller-supplied backend.
pub fn definition(host: Arc<AppHost>) -> AppDefinition {
    octoii_ui::AppShell::mobile(host).definition()
}

/// Entry for a Rust launcher on the UIKit main thread.
#[cfg(target_os = "ios")]
pub fn run(host: Arc<AppHost>) -> Result<(), octara_host_native::ShellError> {
    octara_host_native::run_app(definition(host))
}
