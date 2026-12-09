//! Native desktop launcher.

use std::{ffi::OsString, path::PathBuf, process::ExitCode};

use octoii_ui::AppShell;

enum Mode {
    Fixture,
    Local(Option<PathBuf>),
    Help,
}

fn mode(mut args: impl Iterator<Item = OsString>) -> Result<Mode, &'static str> {
    match args.next() {
        None => Ok(Mode::Local(None)),
        Some(arg) if arg == "--fixture" && args.next().is_none() => Ok(Mode::Fixture),
        Some(arg) if arg == "--help" && args.next().is_none() => Ok(Mode::Help),
        Some(arg) if arg == "--data-dir" => {
            let directory = args.next().ok_or("--data-dir requires a path")?;
            if args.next().is_some() {
                return Err("unexpected argument after --data-dir");
            }
            Ok(Mode::Local(Some(directory.into())))
        }
        _ => Err("expected --fixture or --data-dir PATH"),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn local(directory: Option<PathBuf>) -> Result<AppShell, Box<dyn std::error::Error>> {
    use octoii_host::{
        HostRuntime,
        app::{AppHost, LocalDaemonBackend},
    };
    use std::sync::Arc;

    let directory = directory
        .or_else(|| std::env::var_os("OCTOII_HOME").map(PathBuf::from))
        .or_else(|| std::env::home_dir().map(|home| home.join(".octoii")))
        .ok_or("specify --data-dir or OCTOII_HOME")?;
    let runtime = Arc::new(HostRuntime::new()?);
    let backend = LocalDaemonBackend::connect_profile(runtime.clone(), directory)?;
    Ok(AppShell::desktop(Arc::new(AppHost::new(
        runtime,
        Arc::new(backend),
    ))))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn local(_: Option<PathBuf>) -> Result<AppShell, Box<dyn std::error::Error>> {
    Err("local resident connections are available on macOS and Linux".into())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let shell = match mode(std::env::args_os().skip(1))? {
        Mode::Help => {
            println!("Usage: octoii-desktop [--fixture | --data-dir PATH]");
            return Ok(());
        }
        Mode::Fixture => AppShell::fixture()?.with_platform(octoii_ui::ShellPlatform::Desktop),
        Mode::Local(directory) => local(directory).map_err(|error| {
            format!("cannot connect to the configured Octoii resident: {error}. Use an initialized profile with a running daemon, or run with --fixture.")
        })?,
    };
    octara_host_native::run_app(shell.definition())?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("octoii-desktop: {error}");
            ExitCode::FAILURE
        }
    }
}
