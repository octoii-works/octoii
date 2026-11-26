use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    let result = octoii_desktop::run();
    #[cfg(not(target_os = "macos"))]
    let result: Result<(), &str> = Err("the Octoii desktop app requires macOS");

    if let Err(error) = result {
        eprintln!("octoii-desktop: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
