//! Native screenshots of the desktop using only deterministic presentation data.

use std::process::ExitCode;

#[cfg(target_os = "macos")]
#[path = "../visual_demo/mod.rs"]
mod visual_demo;

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    let result = visual_demo::run();
    #[cfg(not(target_os = "macos"))]
    let result: Result<(), &str> = Err("desktop review requires macOS");

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("octoii-desktop-review: {error}");
            ExitCode::FAILURE
        }
    }
}
