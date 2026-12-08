#[cfg(any(target_os = "macos", target_os = "linux"))]
mod launch;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    if let Err(error) = launch::run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() {
    eprintln!("octoii-daemon supports macOS and Linux");
    std::process::exit(1);
}
