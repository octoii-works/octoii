//! Offline native review. This entry receives fixture projections directly and
//! registers no services, credentials, profile, or daemon connection.

mod main_window;
mod settings;

use std::{
    cell::Cell,
    error::Error,
    fs::{self, File},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

use clap::{Parser, ValueEnum};
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use octara::{App, prelude::ColorScheme};
use octara_host_native::{NativeAppOptions, ShellConfig, ShellError, ShellFrames, ShellHook};
use octoii_ui::WindowMount;

use self::{main_window::MainScene, settings::SettingsScene};

const FRAME_POLL: Duration = Duration::from_millis(40);
const SETTLE: Duration = Duration::from_millis(360);
const TIMEOUT: Duration = Duration::from_secs(16);

#[derive(Parser)]
#[command(about = "Capture or launch the macOS desktop shell with offline sample data")]
struct Args {
    #[arg(long, value_enum)]
    scene: Scene,
    #[arg(long, value_enum)]
    theme: Theme,
    #[arg(long, value_name = "PATH.png")]
    output: Option<PathBuf>,
    #[arg(long)]
    interactive: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Theme {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Scene {
    Left,
    Narrow,
    Above,
    Right,
    Below,
    Agent,
    Palette,
    Activity,
    Interface,
    Themes,
    RemoteHosts,
    Daemon,
    Pairing,
}

impl Scene {
    fn fixture(self) -> Result<MainScene, SettingsScene> {
        match self {
            Self::Left => Ok(MainScene::Left),
            Self::Narrow => Ok(MainScene::Narrow),
            Self::Above => Ok(MainScene::Above),
            Self::Right => Ok(MainScene::Right),
            Self::Below => Ok(MainScene::Below),
            Self::Agent => Ok(MainScene::Agent),
            Self::Palette => Ok(MainScene::Palette),
            Self::Activity => Ok(MainScene::Activity),
            Self::Interface => Err(SettingsScene::Interface),
            Self::Themes => Err(SettingsScene::Themes),
            Self::RemoteHosts => Err(SettingsScene::RemoteHosts),
            Self::Daemon => Err(SettingsScene::Daemon),
            Self::Pairing => Err(SettingsScene::Pairing),
        }
    }
}

struct Export {
    prepare: Option<(MainScene, WindowMount)>,
    scheme: ColorScheme,
    output: PathBuf,
    staged: PathBuf,
    deadline: Instant,
    settled_after: Instant,
    finished: Rc<Cell<bool>>,
}

impl ShellHook for Export {
    fn tick(
        &mut self,
        app: &mut App,
        frames: &ShellFrames<'_>,
    ) -> Result<Option<Duration>, ShellError> {
        if Instant::now() >= self.deadline {
            return Err(ShellError(
                "timed out waiting for a 2× native capture".into(),
            ));
        }
        let Some((&window, _)) = app.runtime().windows().next() else {
            return Ok(Some(FRAME_POLL));
        };
        if let Some((scene, mount)) = self.prepare.take() {
            main_window::prepare(&mount, app, window, scene).map_err(ShellError)?;
            self.settled_after = Instant::now() + SETTLE;
            return Ok(Some(FRAME_POLL));
        }
        if Instant::now() < self.settled_after {
            return Ok(Some(FRAME_POLL));
        }
        let Some(receipt) = frames
            .last_scanout(window)
            .filter(|frame| frame.gpu_complete)
        else {
            return Ok(Some(FRAME_POLL));
        };
        let runtime = app
            .runtime()
            .window(window)
            .expect("capture window is live");
        let geometry = runtime.window_geometry();
        if runtime.presentation().theme.scheme != self.scheme || geometry.scale != 2. {
            return Err(ShellError(
                "expected the requested theme on a 2× display".into(),
            ));
        }
        let native = NSApplication::sharedApplication(
            MainThreadMarker::new().expect("the export runs on the AppKit thread"),
        );
        let Some(native_window) = native.windows().iter().find(|window| window.isKeyWindow())
        else {
            return Ok(Some(FRAME_POLL));
        };
        let expected = (
            (geometry.size.width * 2.) as u32,
            (geometry.size.height * 2.) as u32,
        );
        let captured = capture(native_window.windowNumber(), &self.staged)
            .and_then(|()| png_size(&self.staged))
            .is_ok_and(|size| size == expected);
        if !captured {
            return Ok(Some(SETTLE));
        }
        fs::rename(&self.staged, &self.output).map_err(|error| ShellError(error.to_string()))?;
        println!(
            "Metal scanout {} · {}×{} @2× · {}",
            receipt.stamp.frame,
            expected.0,
            expected.1,
            self.output.display()
        );
        io::stdout()
            .flush()
            .map_err(|error| ShellError(error.to_string()))?;
        self.finished.set(true);
        Ok(None)
    }

    fn shutdown_requested(&self) -> bool {
        self.finished.get()
    }
}

fn capture(number: isize, target: &Path) -> io::Result<()> {
    // Capture our AppKit window after Metal presents so the PNG also includes the native lights.
    let status = Command::new("/usr/sbin/screencapture")
        .args(["-x", "-o", "-l", &number.to_string()])
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("native window capture failed"))
    }
}

fn png_size(path: &Path) -> io::Result<(u32, u32)> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    let header = decoder.read_header_info().map_err(io::Error::other)?;
    Ok((header.width, header.height))
}

struct Interactive {
    prepare: Option<(MainScene, WindowMount)>,
}

impl ShellHook for Interactive {
    fn tick(
        &mut self,
        app: &mut App,
        _frames: &ShellFrames<'_>,
    ) -> Result<Option<Duration>, ShellError> {
        let Some((&window, _)) = app.runtime().windows().next() else {
            return Ok(Some(FRAME_POLL));
        };
        if let Some((scene, mount)) = self.prepare.take() {
            main_window::prepare(&mount, app, window, scene).map_err(ShellError)?;
        }
        Ok(None)
    }
}

pub(super) fn run() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    let scheme = match args.theme {
        Theme::Light => ColorScheme::Light,
        Theme::Dark => ColorScheme::Dark,
    };
    let (app, prepare) = match args.scene.fixture() {
        Ok(scene) => {
            let (app, mount) = main_window::application(scene, scheme);
            (app, Some((scene, mount)))
        }
        Err(scene) => (settings::application(scene, scheme), None),
    };
    let app = app.with_module(octara_modules::haptics::module());
    if args.interactive {
        octara_host_native::run_app_with_options(
            app,
            NativeAppOptions {
                config: Some(ShellConfig::default()),
                hook: Some(Box::new(Interactive { prepare })),
                ..NativeAppOptions::default()
            },
        )?;
        return Ok(());
    }
    let output = args
        .output
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--output is required"))?;
    let output = std::path::absolute(output)?;
    if output
        .extension()
        .is_none_or(|extension| extension != "png")
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "output must be a PNG").into());
    }
    let directory = output.parent().expect("absolute file has a parent");
    fs::create_dir_all(directory)?;
    let stage = tempfile::Builder::new()
        .prefix(".octoii-review-")
        .tempdir_in(directory)?;
    let now = Instant::now();
    let finished = Rc::new(Cell::new(false));
    octara_host_native::run_app_with_options(
        app,
        NativeAppOptions {
            config: Some(ShellConfig::default()),
            hook: Some(Box::new(Export {
                prepare,
                scheme,
                output,
                staged: stage.path().join("native.png"),
                deadline: now + TIMEOUT,
                settled_after: now + SETTLE,
                finished: finished.clone(),
            })),
            ..NativeAppOptions::default()
        },
    )?;
    if finished.get() {
        Ok(())
    } else {
        Err(io::Error::other("review window closed before export").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_inspect::{AgentCommand, AgentRequest, HeadlessDriver};

    #[test]
    fn review_scenes_pass_layout_audit_in_both_themes() {
        for &scene in Scene::value_variants() {
            for scheme in [ColorScheme::Dark, ColorScheme::Light] {
                let mut driver = HeadlessDriver::default();
                let window = match scene.fixture() {
                    Ok(scene) => {
                        let (definition, mount) = main_window::application(scene, scheme);
                        let window = driver.launch(definition).unwrap()[0];
                        main_window::prepare(&mount, driver.app_mut(), window, scene).unwrap();
                        window
                    }
                    Err(scene) => driver.launch(settings::application(scene, scheme)).unwrap()[0],
                };
                let receipt = driver.execute(AgentRequest::new(Some(window), AgentCommand::Audit));
                let tree = driver.app().runtime().window(window).unwrap().tree();
                let modal = tree.front_modal();
                // The audit also lists background controls purposefully fenced by a modal.
                let unexpected: Vec<_> = receipt
                    .findings
                    .as_ref()
                    .expect("audit produced a report")
                    .iter()
                    .filter(|finding| {
                        !(matches!(scene, Scene::Palette | Scene::Pairing)
                            && finding.code == "DEAD_FOCUS_TARGET"
                            && finding.message == "The focus target is outside the active modal."
                            && finding.node.node().zip(modal).is_some_and(|(node, modal)| {
                                tree.focus() != Some(node) && !tree.is_in_modal_scope(node, modal)
                            }))
                    })
                    .collect();
                assert!(
                    receipt.ok && unexpected.is_empty(),
                    "{scene:?} {scheme:?}: {:?}",
                    unexpected,
                );
            }
        }
    }
}
