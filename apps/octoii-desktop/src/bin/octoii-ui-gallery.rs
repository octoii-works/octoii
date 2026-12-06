//! Native Metal export of the isolated Component Gallery.

use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    let result = macos::run();
    #[cfg(not(target_os = "macos"))]
    let result: Result<(), &str> = Err("native Gallery export requires macOS");

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("octoii-ui-gallery: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        cell::RefCell,
        error::Error,
        fs::{self, File},
        io::{self, BufReader},
        path::{Path, PathBuf},
        rc::Rc,
        time::{Duration, Instant},
    };

    use clap::{Parser, ValueEnum};
    use octara::{
        App,
        prelude::{ColorScheme, WindowGeometry, WindowMaterial},
    };
    use octara_host_native::{
        LaunchCapture, NativeAppOptions, ShellConfig, ShellError, ShellFrames, ShellHook,
    };
    use octoii_ui::design::gallery::{self, Screen};

    const MIN_WIDTH: f32 = 1280.0;
    const MIN_HEIGHT: f32 = 860.0;
    const SETTLE_DELAY: Duration = Duration::from_millis(400);
    const EXPORT_TIMEOUT: Duration = Duration::from_secs(12);
    const POLL_INTERVAL: Duration = Duration::from_millis(20);

    #[derive(Parser)]
    #[command(
        name = "octoii-ui-gallery",
        about = "Export one synthetic Component Gallery window from the macOS Metal host"
    )]
    struct Args {
        #[arg(long, value_enum)]
        screen: GalleryScreen,
        #[arg(long, value_enum)]
        theme: Theme,
        #[arg(long, value_name = "PATH.png")]
        output: PathBuf,
    }

    #[derive(Clone, Copy, ValueEnum)]
    enum GalleryScreen {
        Foundations,
        ShellAndOverlays,
        SettingsCards,
        AgentStreamAndComposer,
    }

    impl From<GalleryScreen> for Screen {
        fn from(screen: GalleryScreen) -> Self {
            match screen {
                GalleryScreen::Foundations => Self::Foundations,
                GalleryScreen::ShellAndOverlays => Self::ShellAndOverlays,
                GalleryScreen::SettingsCards => Self::SettingsCards,
                GalleryScreen::AgentStreamAndComposer => Self::AgentStreamAndComposer,
            }
        }
    }

    #[derive(Clone, Copy, ValueEnum)]
    enum Theme {
        Light,
        Dark,
    }

    impl From<Theme> for ColorScheme {
        fn from(theme: Theme) -> Self {
            match theme {
                Theme::Light => Self::Light,
                Theme::Dark => Self::Dark,
            }
        }
    }

    struct Export {
        capture: PathBuf,
        scheme: ColorScheme,
        deadline: Instant,
        result: Rc<RefCell<Option<io::Result<Receipt>>>>,
    }

    struct Receipt {
        physical: (u32, u32),
        frame: u64,
    }

    impl ShellHook for Export {
        fn tick(
            &mut self,
            app: &mut App,
            frames: &ShellFrames<'_>,
        ) -> Result<Option<Duration>, ShellError> {
            let result = self.verify(app, frames);
            match result {
                Ok(None) if Instant::now() < self.deadline => return Ok(Some(POLL_INTERVAL)),
                Ok(None) => {
                    self.result.replace(Some(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for a native Metal frame and its Gallery PNG",
                    ))));
                }
                Ok(Some(receipt)) => {
                    self.result.replace(Some(Ok(receipt)));
                }
                Err(error) => {
                    self.result.replace(Some(Err(error)));
                }
            }
            Ok(None)
        }

        fn shutdown_requested(&self) -> bool {
            self.result.borrow().is_some()
        }
    }

    impl Export {
        fn verify(&self, app: &App, frames: &ShellFrames<'_>) -> io::Result<Option<Receipt>> {
            let mut windows = app.runtime().windows();
            let Some((id, window)) = windows.next() else {
                return Ok(None);
            };
            if windows.next().is_some() {
                return Err(io::Error::other(
                    "the Gallery must declare exactly one window",
                ));
            }
            let Some(frame) = frames
                .last_scanout(*id)
                .filter(|receipt| receipt.gpu_complete)
            else {
                return Ok(None);
            };
            let file = match File::open(&self.capture) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            if window.presentation().theme.scheme != self.scheme {
                return Err(io::Error::other(
                    "the native window did not apply the requested Gallery theme",
                ));
            }
            if !matches!(window.presentation().material, WindowMaterial::Vibrancy(_)) {
                return Err(io::Error::other(
                    "the native Gallery window must use Vibrancy",
                ));
            }
            let expected = physical_size(window.window_geometry())?;
            let mut decoder = png::Decoder::new(BufReader::new(file));
            let info = decoder.read_header_info().map_err(io::Error::other)?;
            let physical = (info.width, info.height);
            if physical != expected {
                return Err(io::Error::other(format!(
                    "expected a {}×{} PNG at 2×, got {}×{}",
                    expected.0, expected.1, physical.0, physical.1,
                )));
            }
            Ok(Some(Receipt {
                physical,
                frame: frame.stamp.frame,
            }))
        }
    }

    fn physical_size(geometry: WindowGeometry) -> io::Result<(u32, u32)> {
        let (width, height) = (geometry.size.width, geometry.size.height);
        if geometry.scale != 2.0 {
            return Err(io::Error::other(format!(
                "Gallery export requires a 2× display, got {}×",
                geometry.scale
            )));
        }
        if !width.is_finite()
            || !height.is_finite()
            || width < MIN_WIDTH
            || height < MIN_HEIGHT
            || width % 2.0 != 0.0
            || height % 2.0 != 0.0
        {
            return Err(io::Error::other(format!(
                "Gallery needs an even logical viewport of at least 1280×860, got {width}×{height}"
            )));
        }
        Ok(((width * 2.0) as u32, (height * 2.0) as u32))
    }

    fn output_path(path: &Path) -> io::Result<PathBuf> {
        if path.extension().is_none_or(|extension| extension != "png") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "output needs a .png extension",
            ));
        }
        std::path::absolute(path)
    }

    pub(super) fn run() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        let output = output_path(&args.output)?;
        let directory = output.parent().expect("absolute PNG path has a parent");
        fs::create_dir_all(directory)?;
        let staging = tempfile::Builder::new()
            .prefix(".octoii-gallery-")
            .tempdir_in(directory)?;
        let capture = staging.path().join("capture.png");
        let scheme = args.theme.into();
        let result = Rc::new(RefCell::new(None));
        let hook = Export {
            capture: capture.clone(),
            scheme,
            deadline: Instant::now() + EXPORT_TIMEOUT,
            result: Rc::clone(&result),
        };
        let config = ShellConfig {
            capture: Some(LaunchCapture {
                path: capture.clone(),
                after: SETTLE_DELAY,
            }),
            ..ShellConfig::default()
        };
        octara_host_native::run_app_with_options(
            gallery::app(args.screen.into(), scheme),
            NativeAppOptions {
                config: Some(config),
                hook: Some(Box::new(hook)),
                ..NativeAppOptions::default()
            },
        )?;
        let receipt = result
            .take()
            .ok_or_else(|| io::Error::other("Gallery closed before capture completed"))??;
        fs::rename(capture, &output)?;
        println!(
            "Metal PNG · {}×{} @2x · native scanout {} · {}",
            receipt.physical.0,
            receipt.physical.1,
            receipt.frame,
            output.display()
        );
        Ok(())
    }
}
